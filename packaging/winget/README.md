# WinGet Packaging (`M-K-B-Solutions.Ratrix`)

Ratrix publishes dual-scope (`user` default via `/CURRENTUSER`, optional `machine` via `/ALLUSERS`) Inno Setup 6 manifests matching `assets/windows/ratrix.iss` (`AppId=io.github.m_k_b_solutions.Ratrix`, `ProductCode=io.github.m_k_b_solutions.Ratrix_is1`).

## Initial Submission (`microsoft/winget-pkgs`)

Once the first release containing `ratrix-v<version>-x86_64-windows-setup.exe` is published on GitHub Releases:

1. Download `SHA256SUMS.txt` from the release.
2. Generate the manifests into a local fork/clone of `microsoft/winget-pkgs`:

   ```bash
   python3 packaging/winget/generate_manifests.py \
     --version 0.4.7 \
     --sums-file SHA256SUMS.txt \
     --out /path/to/winget-pkgs
   ```

3. On Windows, validate the generated directory before opening the PR:

   ```powershell
   winget validate --manifest C:\path\to\winget-pkgs\manifests\m\M-K-B-Solutions\Ratrix\0.4.7
   ```

4. Submit a pull request to `microsoft/winget-pkgs` with the three generated files under `manifests/m/M-K-B-Solutions/Ratrix/<version>/`.

## Automated Updates on Release

After the initial package is accepted into `microsoft/winget-pkgs`, `.github/workflows/release.yml` includes a `publish-winget` job powered by `vedantmgoyal9/winget-releaser@v2`.

- It runs automatically only on stable tag pushes (`vX.Y.Z`, skipping prereleases).
- It requires a classic GitHub Personal Access Token stored in the `WINGET_TOKEN` repository secret with the `public_repo` scope (and `workflow` if fork syncing is desired).
- When `WINGET_TOKEN` is unset, the job logs a skip message and succeeds without failing the release workflow.
