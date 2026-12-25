// Minimal test-only rust/cxx.h shim for compiling vendor/webrtc-sys C++ units
// directly with clang++ against libwebrtc.a without Cargo cxxbridge codegen.

#ifndef WEBRTC_SYS_TEST_SHIM_RUST_CXX_H_
#define WEBRTC_SYS_TEST_SHIM_RUST_CXX_H_

#include <string>
#include <vector>

namespace rust {

template <typename T>
class Vec : public std::vector<T> {
 public:
  using std::vector<T>::vector;
};

class String : public std::string {
 public:
  using std::string::string;
};

template <typename Sig>
class Fn {};

}  // namespace rust

#endif  // WEBRTC_SYS_TEST_SHIM_RUST_CXX_H_
