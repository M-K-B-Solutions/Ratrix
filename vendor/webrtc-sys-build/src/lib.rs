// Copyright 2025 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
// Ratrix patch: on Linux targets, generates a sanitized copy of `libwebrtc.a` whose
// `pipewire_stubs.o` `pw_*` weak-hidden thunks are renamed and localized (`STB_LOCAL`)
// while keeping `modules_portal::InitializeStubs` intact, so all `pw_*` calls resolve
// dynamically against `libpipewire-0.3.so.0` (`U pw_init`) instead of NULL stub pointers.

#![forbid(unsafe_code)]

use std::{
    collections::HashSet,
    env,
    fs::{self, File},
    io::{self, BufRead, Write},
    path::{self, PathBuf},
    process::Command,
};
#[cfg(target_os = "linux")]
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{anyhow, Context, Result};
use fs2::FileExt;
use regex::Regex;
use reqwest::StatusCode;

pub const SCRATH_PATH: &str = "livekit_webrtc";
pub const WEBRTC_TAG: &str = "webrtc-a545de4";
pub const IGNORE_DEFINES: [&str; 2] = ["CR_CLANG_REVISION", "CR_XCODE_VERSION"];

#[cfg(target_os = "linux")]
const SANITIZE_FORMAT_VERSION: &str = "v1";

#[cfg(target_os = "linux")]
const DISABLED_PW_STUB_PREFIX: &str = "__webrtc_disabled_stub_";

#[cfg(target_os = "linux")]
static LINUX_PIPEWIRE_SANITIZE_EMITTED: AtomicBool = AtomicBool::new(false);

pub fn target_os() -> String {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let target = env::var("TARGET").unwrap();
    let is_simulator = target.ends_with("-sim");

    match target_os.as_str() {
        "windows" => "win",
        "macos" => "mac",
        "ios" => {
            if is_simulator {
                "ios-simulator"
            } else {
                "ios-device"
            }
        }
        _ => &target_os,
    }
    .to_string()
}

pub fn target_arch() -> String {
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    match target_arch.as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => &target_arch,
    }
    .to_owned()
}

/// The full name of the webrtc library, e.g. `linux-x64-release`.
pub fn webrtc_triple() -> String {
    let profile = if use_debug() { "debug" } else { "release" };
    format!("{}-{}-{}", target_os(), target_arch(), profile)
}

/// Using debug builds of webrtc is still experimental for now.
/// On Windows, Rust doesn't link against libcmtd on debug, which is an issue.
/// Default to false (even on cargo debug).
pub fn use_debug() -> bool {
    let var = env::var("LK_DEBUG_WEBRTC");
    var.is_ok() && var.unwrap() == "true"
}

/// The location of the custom build is defined by the user.
pub fn custom_dir() -> Option<path::PathBuf> {
    if let Ok(path) = env::var("LK_CUSTOM_WEBRTC") {
        return Some(path::PathBuf::from(path));
    }
    None
}

/// Location of the downloaded webrtc binaries.
pub fn prebuilt_dir() -> path::PathBuf {
    let target_dir = scratch::path(SCRATH_PATH);
    path::Path::new(&target_dir).join(format!(
        "livekit/{}-{}/{}",
        webrtc_triple(),
        WEBRTC_TAG,
        webrtc_triple()
    ))
}

pub fn download_url() -> String {
    format!(
        "https://github.com/livekit/rust-sdks/releases/download/{}/webrtc-{}.zip",
        WEBRTC_TAG,
        webrtc_triple()
    )
}

/// Used location of libwebrtc depending on whether it's a custom build or not.
///
/// On Linux target builds, when `lib/libwebrtc.a` is already present, this emits a
/// higher-priority `cargo:rustc-link-search=native=<sanitized_dir>` BEFORE `webrtc-sys`
/// emits `<webrtc_dir>/lib` so `static=webrtc` links the sanitized archive without
/// shadowing `libpipewire-0.3.so.0`.
pub fn webrtc_dir() -> path::PathBuf {
    let dir = raw_webrtc_dir();
    #[cfg(target_os = "linux")]
    maybe_prepare_linux_sanitized_webrtc_lib(&dir);
    dir
}

fn raw_webrtc_dir() -> path::PathBuf {
    if let Some(path) = custom_dir() {
        return path;
    }

    prebuilt_dir()
}

pub fn webrtc_defines() -> Vec<(String, Option<String>)> {
    // read preprocessor definitions from webrtc.ninja
    let defines_re = Regex::new(r"-D(\w+)(?:=([^\s]+))?").unwrap();
    let dir = webrtc_dir();
    let mut files = vec![dir.join("webrtc.ninja")];
    // include desktop_capture.ninja to avoid ABI mismatch for DesktopCaptureOptions due to WEBRTC_USE_X11 missing
    // libwebrtc does not implement desktop capture on Android
    if env::var("CARGO_CFG_TARGET_OS").unwrap() != "android" {
        files.push(dir.join("desktop_capture.ninja"));
    }

    let mut seen = HashSet::new();
    let mut vec = Vec::new();

    for path in files {
        let gni = fs::File::open(&path)
            .unwrap_or_else(|e| panic!("Could not open ninja file: {path:?}\n{e:?}"));

        let mut defines_line = String::default();
        io::BufReader::new(gni)
            .read_line(&mut defines_line)
            .unwrap();
        for cap in defines_re.captures_iter(&defines_line) {
            let define_name = &cap[1];
            let define_value = cap.get(2).map(|m| m.as_str());
            if IGNORE_DEFINES.contains(&define_name) {
                continue;
            }
            let value = define_value.map(str::to_string);
            let name = define_name.to_owned();
            if seen.insert((name.clone(), value.clone())) {
                vec.push((name, value));
            }
        }
    }

    vec
}

pub fn configure_jni_symbols() -> Result<()> {
    download_webrtc().context("Failed to download WebRTC binaries for JNI configuration")?;

    let toolchain = android_ndk_toolchain().context("Failed to locate Android NDK toolchain")?;
    let toolchain_bin = toolchain.join("bin");

    let webrtc_dir = webrtc_dir();
    let webrtc_lib = webrtc_dir.join("lib");

    let out_dir = path::PathBuf::from(env::var("OUT_DIR").unwrap());

    // Find JNI symbols
    let readelf_output = Command::new(toolchain_bin.join("llvm-readelf"))
        .arg("-Ws")
        .arg(webrtc_lib.join("libwebrtc.a"))
        .output()
        .expect("failed to run llvm-readelf");

    let jni_regex = Regex::new(r"(Java_livekit_org_webrtc.*)").unwrap();
    let content = String::from_utf8_lossy(&readelf_output.stdout);
    let jni_symbols: Vec<&str> = jni_regex
        .captures_iter(&content)
        .map(|cap| cap.get(1).unwrap().as_str())
        .collect();

    if jni_symbols.is_empty() {
        return Err(anyhow!("No JNI symbols found"));
    }

    // Keep JNI symbols
    for symbol in &jni_symbols {
        println!("cargo:rustc-link-arg=-Wl,--undefined={}", symbol);
    }

    // Version script
    let vs_path = out_dir.join("webrtc_jni.map");
    let mut vs_file = fs::File::create(&vs_path).context("Failed to create version script file")?;

    let jni_symbols = jni_symbols.join("; ");
    write!(vs_file, "JNI_WEBRTC {{\n\tglobal: {}; \n}};", jni_symbols)
        .context("Failed to write version script")?;

    println!(
        "cargo:rustc-link-arg=-Wl,--version-script={}",
        vs_path.display()
    );

    Ok(())
}

pub fn download_webrtc() -> Result<()> {
    let dir = scratch::path(SCRATH_PATH);
    fs::create_dir_all(&dir).context("Failed to create scratch_path")?;
    let flock = File::create(dir.join(".lock"))
        .context("Failed to create lock file for WebRTC download")?;
    flock
        .lock_exclusive()
        .context("Failed to acquire exclusive lock for WebRTC download")?;

    let webrtc_dir = raw_webrtc_dir();
    if webrtc_dir.exists() {
        #[cfg(target_os = "linux")]
        maybe_prepare_linux_sanitized_webrtc_lib(&webrtc_dir);
        return Ok(());
    }

    let mut resp = reqwest::blocking::get(download_url());
    for attempt in 1..3 {
        let transient = match &resp {
            Ok(resp) => {
                resp.status().is_server_error() || resp.status() == StatusCode::TOO_MANY_REQUESTS
            }
            Err(_) => true,
        };
        if !transient {
            break;
        }
        println!(
            "cargo:warning=webrtc download attempt {} failed, retrying in 5s...",
            attempt
        );
        std::thread::sleep(std::time::Duration::from_secs(5));
        resp = reqwest::blocking::get(download_url());
    }
    let mut resp = resp.context("Failed to send HTTP request to download WebRTC")?;
    if resp.status() != StatusCode::OK {
        return Err(anyhow!("failed to download webrtc: {}", resp.status()));
    }

    let out_dir = env::var("OUT_DIR").unwrap();
    let tmp_path = PathBuf::from(out_dir).join("webrtc.zip");
    let mut file = fs::File::options()
        .write(true)
        .read(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
        .context("Failed to create temporary file for WebRTC download")?;
    resp.copy_to(&mut file)
        .context("Failed to write WebRTC download to temporary file")?;

    let tmp_extract = webrtc_dir
        .parent()
        .unwrap()
        .join(format!(".{}.tmp", webrtc_triple()));
    let _ = fs::remove_dir_all(&tmp_extract);
    fs::create_dir_all(&tmp_extract).context("Failed to create temp extraction dir")?;

    let mut archive = zip::ZipArchive::new(file).context("Failed to open WebRTC zip archive")?;
    archive
        .extract(&tmp_extract)
        .context("Failed to extract WebRTC archive")?;
    drop(archive);

    fs::rename(tmp_extract.join(webrtc_triple()), &webrtc_dir)
        .context("Failed to move extracted WebRTC into place")?;
    let _ = fs::remove_dir_all(&tmp_extract);

    #[cfg(target_os = "linux")]
    ensure_owner_readable(&webrtc_dir).context("Failed to normalize libwebrtc file permissions")?;

    fs::remove_file(&tmp_path).context("Failed to remove temporary WebRTC zip file")?;

    #[cfg(target_os = "linux")]
    maybe_prepare_linux_sanitized_webrtc_lib(&webrtc_dir);

    Ok(())
}

#[cfg(target_os = "linux")]
fn ensure_owner_readable(root: &path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fn walk(p: &path::Path) -> Result<()> {
        let meta = fs::symlink_metadata(p)?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        let mut perms = meta.permissions();
        let mut mode = perms.mode();
        mode |= 0o600;
        if meta.is_dir() {
            mode |= 0o100;
        }
        perms.set_mode(mode);
        let _ = fs::set_permissions(p, perms);
        if meta.is_dir() {
            for entry in fs::read_dir(p)? {
                walk(&entry?.path())?;
            }
        }
        Ok(())
    }
    walk(root)
}

#[cfg(target_os = "linux")]
fn maybe_prepare_linux_sanitized_webrtc_lib(webrtc_dir: &Path) {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }

    let src_archive = webrtc_dir.join("lib").join("libwebrtc.a");
    if !src_archive.exists() {
        return;
    }

    if LINUX_PIPEWIRE_SANITIZE_EMITTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    match prepare_sanitized_linux_webrtc_dir(webrtc_dir, &src_archive) {
        Ok(sanitized_dir) => {
            println!("cargo:rustc-link-search=native={}", sanitized_dir.display());
            println!("cargo:rustc-link-lib=dylib=pipewire-0.3");
        }
        Err(err) => {
            panic!(
                "Failed sanitizing libwebrtc.a PipeWire stubs on Linux ({}): {err:#}",
                src_archive.display()
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn prepare_sanitized_linux_webrtc_dir(webrtc_dir: &Path, src_archive: &Path) -> Result<PathBuf> {
    let sanitized_dir = if custom_dir().is_some() {
        let out_dir = PathBuf::from(
            env::var("OUT_DIR").context("OUT_DIR not set while sanitizing custom libwebrtc.a")?,
        );
        out_dir.join("webrtc-lib-no-pw-stubs")
    } else {
        webrtc_dir.join("lib-no-pw-stubs")
    };

    fs::create_dir_all(&sanitized_dir).with_context(|| {
        format!(
            "failed creating sanitized libwebrtc dir {}",
            sanitized_dir.display()
        )
    })?;

    // Use a dedicated lockfile distinct from `download_webrtc`'s `.lock` to prevent self-deadlock.
    let lock_path = sanitized_dir.join(".ratrix-pw-sanitize.lock");
    let lock_file = File::create(&lock_path)
        .with_context(|| format!("failed opening sanitize lock {}", lock_path.display()))?;
    lock_file
        .lock_exclusive()
        .context("failed acquiring exclusive lock for libwebrtc PipeWire sanitization")?;

    let expected_stamp = compute_archive_stamp(src_archive)?;
    let dst_archive = sanitized_dir.join("libwebrtc.a");
    let stamp_path = sanitized_dir.join(".source-stamp");

    if dst_archive.exists() {
        if let Ok(existing_stamp) = fs::read_to_string(&stamp_path) {
            if existing_stamp == expected_stamp {
                return Ok(sanitized_dir);
            }
        }
    }

    let work_dir = sanitized_dir.join(format!(".work-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir)
        .with_context(|| format!("failed creating temp work dir {}", work_dir.display()))?;

    let sanitize_result = (|| -> Result<()> {
        let staged_archive = work_dir.join("libwebrtc.a");
        sanitize_archive_pipewire_stubs(src_archive, &staged_archive, &work_dir)?;

        let tmp_dst = sanitized_dir.join(format!(".libwebrtc.a.tmp.{}", std::process::id()));
        fs::rename(&staged_archive, &tmp_dst).context("failed staging sanitized libwebrtc.a")?;
        fs::rename(&tmp_dst, &dst_archive).context("failed installing sanitized libwebrtc.a")?;
        fs::write(&stamp_path, expected_stamp).context("failed writing sanitize source stamp")?;
        Ok(())
    })();

    let _ = fs::remove_dir_all(&work_dir);
    sanitize_result?;

    Ok(sanitized_dir)
}

#[cfg(target_os = "linux")]
fn compute_archive_stamp(path: &Path) -> Result<String> {
    let meta = fs::metadata(path)
        .with_context(|| format!("failed reading metadata for {}", path.display()))?;
    let (secs, nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    Ok(format!(
        "{SANITIZE_FORMAT_VERSION}:{}:{secs}:{nanos}\n",
        meta.len()
    ))
}

#[cfg(target_os = "linux")]
fn sanitize_archive_pipewire_stubs(
    src_archive: &Path,
    dst_archive: &Path,
    work_dir: &Path,
) -> Result<()> {
    let ar_bin = find_tool(&["ar", "llvm-ar"])?;
    let nm_bin = find_tool(&["nm", "llvm-nm"])?;
    let objcopy_bin = find_tool(&["objcopy", "llvm-objcopy"])?;

    fs::copy(src_archive, dst_archive).with_context(|| {
        format!(
            "failed copying {} to {}",
            src_archive.display(),
            dst_archive.display()
        )
    })?;

    let list_out = Command::new(&ar_bin)
        .arg("t")
        .arg(dst_archive)
        .output()
        .with_context(|| format!("failed running `{ar_bin} t`"))?;
    if !list_out.status.success() {
        return Err(anyhow!(
            "`{ar_bin} t` failed: {}",
            String::from_utf8_lossy(&list_out.stderr)
        ));
    }

    let stub_members = filter_pipewire_stub_members(&String::from_utf8_lossy(&list_out.stdout));
    if stub_members.is_empty() {
        return Ok(());
    }

    let mut modified_members = Vec::new();
    for member in stub_members {
        let extract = Command::new(&ar_bin)
            .current_dir(work_dir)
            .arg("x")
            .arg(dst_archive)
            .arg(&member)
            .output()
            .with_context(|| format!("failed extracting `{member}` with `{ar_bin}`"))?;
        if !extract.status.success() {
            return Err(anyhow!(
                "`{ar_bin} x` failed for `{member}`: {}",
                String::from_utf8_lossy(&extract.stderr)
            ));
        }

        let obj_path = work_dir.join(&member);
        let nm_out = Command::new(&nm_bin)
            .args(["--defined-only", "-P"])
            .arg(&obj_path)
            .output()
            .with_context(|| format!("failed running `{nm_bin}` on `{member}`"))?;
        if !nm_out.status.success() {
            return Err(anyhow!(
                "`{nm_bin}` failed for `{member}`: {}",
                String::from_utf8_lossy(&nm_out.stderr)
            ));
        }

        let pw_syms = parse_defined_pw_stub_symbols(&String::from_utf8_lossy(&nm_out.stdout));
        if pw_syms.is_empty() {
            continue;
        }

        // Pass 1: rename every weak/global `pw_*` stub thunk so it cannot shadow `libpipewire-0.3.so.0`.
        let mut redef_cmd = Command::new(&objcopy_bin);
        for sym in &pw_syms {
            redef_cmd
                .arg("--redefine-sym")
                .arg(format!("{sym}={DISABLED_PW_STUB_PREFIX}{sym}"));
        }
        redef_cmd.arg(&obj_path);
        let redef_out = redef_cmd.output().with_context(|| {
            format!("failed running `{objcopy_bin}` redefine pass on `{member}`")
        })?;
        if !redef_out.status.success() {
            return Err(anyhow!(
                "`{objcopy_bin}` redefine pass failed on `{member}`: {}",
                String::from_utf8_lossy(&redef_out.stderr)
            ));
        }

        // Pass 2: localize the renamed stub thunks (`STB_LOCAL`) so they disappear from the archive index.
        let mut loc_cmd = Command::new(&objcopy_bin);
        for sym in &pw_syms {
            loc_cmd
                .arg("--localize-symbol")
                .arg(format!("{DISABLED_PW_STUB_PREFIX}{sym}"));
        }
        loc_cmd.arg(&obj_path);
        let loc_out = loc_cmd.output().with_context(|| {
            format!("failed running `{objcopy_bin}` localize pass on `{member}`")
        })?;
        if !loc_out.status.success() {
            return Err(anyhow!(
                "`{objcopy_bin}` localize pass failed on `{member}`: {}",
                String::from_utf8_lossy(&loc_out.stderr)
            ));
        }

        // Verify zero global/weak `pw_*` definitions remain in the sanitized object file.
        let verify_out = Command::new(&nm_bin)
            .args(["--defined-only", "-P"])
            .arg(&obj_path)
            .output()
            .with_context(|| format!("failed verifying `{member}` with `{nm_bin}`"))?;
        let remaining = parse_defined_pw_stub_symbols(&String::from_utf8_lossy(&verify_out.stdout));
        if !remaining.is_empty() {
            return Err(anyhow!(
                "PipeWire stub symbols remained defined in `{member}` after sanitization: {remaining:?}"
            ));
        }

        modified_members.push(member);
    }

    if !modified_members.is_empty() {
        let mut replace_cmd = Command::new(&ar_bin);
        replace_cmd
            .current_dir(work_dir)
            .arg("rcs")
            .arg(dst_archive);
        for member in &modified_members {
            replace_cmd.arg(member);
        }
        let replace_out = replace_cmd
            .output()
            .with_context(|| format!("failed repacking sanitized archive with `{ar_bin}`"))?;
        if !replace_out.status.success() {
            return Err(anyhow!(
                "`{ar_bin} rcs` failed: {}",
                String::from_utf8_lossy(&replace_out.stderr)
            ));
        }
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn find_tool(candidates: &[&str]) -> Result<String> {
    for &tool in candidates {
        if Command::new(tool).arg("--version").output().is_ok() {
            return Ok(tool.to_owned());
        }
    }
    Err(anyhow!(
        "none of the required Linux binutils tools ({}) were found in PATH",
        candidates.join(", ")
    ))
}

#[cfg(any(target_os = "linux", test))]
fn filter_pipewire_stub_members(ar_table_stdout: &str) -> Vec<String> {
    let mut members = Vec::new();
    for line in ar_table_stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("pipewire_stub") && lower.ends_with(".o") {
            members.push(trimmed.to_owned());
        }
    }
    members
}

#[cfg(any(target_os = "linux", test))]
fn parse_defined_pw_stub_symbols(nm_posix_stdout: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in nm_posix_stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(sym_type) = parts.next() else {
            continue;
        };
        // Uppercase `T` / `W` denote external/weak defined text symbols (functions).
        if matches!(sym_type, "T" | "W") && name.starts_with("pw_") && seen.insert(name.to_owned())
        {
            out.push(name.to_owned());
        }
    }
    out
}

pub fn android_ndk_toolchain() -> Result<path::PathBuf> {
    let host_os = host_os();

    let home = env::var("HOME");
    let local = env::var("LOCALAPPDATA");

    let home = if host_os == Some("linux") {
        path::PathBuf::from(home.unwrap())
    } else if host_os == Some("darwin") {
        path::PathBuf::from(home.unwrap()).join("Library")
    } else if host_os == Some("windows") {
        path::PathBuf::from(local.unwrap())
    } else {
        return Err(anyhow!("Unsupported host OS"));
    };

    let ndk_dir = || -> Option<path::PathBuf> {
        let ndk_env = env::var("ANDROID_NDK_HOME");
        if let Ok(ndk_env) = ndk_env {
            return Some(path::PathBuf::from(ndk_env));
        }

        let ndk_dir = home.join("Android/sdk/ndk");
        if !ndk_dir.exists() {
            return None;
        }

        let versions = fs::read_dir(ndk_dir.clone());
        if versions.is_err() {
            return None;
        }

        let version = versions
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|dir| dir.file_name().to_str().map(ToOwned::to_owned))
            .filter_map(|dir| semver::Version::parse(&dir).ok())
            .max_by(semver::Version::cmp);

        version.as_ref()?;

        let version = version.unwrap();
        Some(ndk_dir.join(version.to_string()))
    }();

    if let Some(ndk_dir) = ndk_dir {
        let llvm_dir = if host_os == Some("linux") {
            "linux-x86_64"
        } else if host_os == Some("darwin") {
            "darwin-x86_64"
        } else if host_os == Some("windows") {
            "windows-x86_64"
        } else {
            return Err(anyhow!("Unsupported host OS"));
        };

        Ok(ndk_dir.join(format!("toolchains/llvm/prebuilt/{}", llvm_dir)))
    } else {
        Err(anyhow!(
            "Android NDK not found, please set ANDROID_NDK_HOME to your NDK path"
        ))
    }
}

fn host_os() -> Option<&'static str> {
    let host = env::var("HOST").unwrap();
    if host.contains("darwin") {
        Some("darwin")
    } else if host.contains("linux") {
        Some("linux")
    } else if host.contains("windows") {
        Some("windows")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_only_pipewire_stub_object_members() {
        let ar_listing = "\
pipewire_utils.o
pipewire_stubs.o
shared_screencast_stream.o
pipewire_stubs.cc.o
";
        assert_eq!(
            filter_pipewire_stub_members(ar_listing),
            vec![
                "pipewire_stubs.o".to_owned(),
                "pipewire_stubs.cc.o".to_owned()
            ]
        );
    }

    #[test]
    fn parses_only_external_and_weak_pw_function_stubs() {
        let nm_out = "\
_ZL11pw_init_ptr b 0000000000000000 0000000000000008
_ZN14modules_portal18InitializePipewireEPv T 0000000000000000 0000000000000d59
pw_init W 0000000000000000 000000000000000b
pw_context_new W 0000000000000000 000000000000000b
pw_local_helper t 0000000000000000 0000000000000010
pw_const_table r 0000000000000000 0000000000000020
pw_init W 0000000000000000 000000000000000b
";
        assert_eq!(
            parse_defined_pw_stub_symbols(nm_out),
            vec!["pw_init".to_owned(), "pw_context_new".to_owned()]
        );
    }
}
