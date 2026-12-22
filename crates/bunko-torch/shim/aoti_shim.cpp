// Thin C ABI over torch::inductor::AOTIModelPackageLoader for the Rust (tch) side.
// Tensors cross as at::Tensor* (tch's C_tensor); outputs are heap-allocated for tch to own.
// No platform calls here: loading the GPU half of libtorch is done from Rust (libloading),
// so this file builds unchanged on Linux, Windows and macOS.
#include <torch/csrc/inductor/aoti_package/model_package_loader.h>
#include <torch/csrc/inductor/aoti_runner/model_container_runner.h>
#include <torch/csrc/inductor/aoti_torch/c/shim.h>
#include <ATen/ATen.h>
#include <ATen/DynamicLibrary.h>
#include <c10/util/env.h>
#include <algorithm>
#include <atomic>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <optional>
#include <string>
#include <unordered_map>
#include <vector>

// What the packages hold now (`bt_aoti_live`): packages, and tensor handles made for the
// constants bound to them. A bind counts one for each constant, so one that is not taken
// over (`own_bound_handles`) stays in the count for good, as it does in memory. Once a bind
// has failed in the model library they are not known any more (`handles_unknown`).
static std::atomic<int64_t> live_packages{0}, live_handles{0};
static std::atomic<bool> handles_unknown{false};

// One loaded package: libtorch's loader, and the tensor handles its model library made for
// the constants bound to it (see `own_bound_handles`).
struct Package {
  std::unique_ptr<torch::inductor::AOTIModelPackageLoader> loader;
  std::vector<AtenTensorHandle> bound;

  Package() { ++live_packages; }
  ~Package() {
    loader.reset();
    // Nothing reads the constants once the model library's container is gone.
    for (AtenTensorHandle h : bound) {
      aoti_torch_delete_tensor_object(h);
      --live_handles;
    }
    --live_packages;
  }
};

static torch::inductor::AOTIModelPackageLoader* loader_of(void* h) {
  return ((Package*)h)->loader.get();
}

extern "C" {

static char* dup_err(const std::string& s) {
  char* p = (char*)malloc(s.size() + 1);
  if (p) memcpy(p, s.c_str(), s.size() + 1);
  return p;
}

void bt_aoti_free_err(char* e) { free(e); }

// `path` is a .pt2 zip (extracted to the temp directory by libtorch) or that zip
// unpacked into a directory (loaded in place). device_index -1 = the CPU.
void* bt_aoti_load(const char* path, int device_index, char** err) {
  try {
    auto p = std::make_unique<Package>();
    p->loader = std::make_unique<torch::inductor::AOTIModelPackageLoader>(
        path, "model", false, 1, (c10::DeviceIndex)device_index);
    return p.release();
  } catch (const std::exception& e) {
    *err = dup_err(e.what());
    return nullptr;
  } catch (...) {
    *err = dup_err("unknown C++ exception while loading");
    return nullptr;
  }
}

void bt_aoti_drop(void* h) { delete (Package*)h; }

// The package metadata value of `key` (malloc'd; free with bt_aoti_free_err), or null.
char* bt_aoti_metadata(void* h, const char* key) {
  try {
    auto meta = loader_of(h)->get_metadata();
    auto it = meta.find(key);
    if (it == meta.end()) return nullptr;
    return dup_err(it->second);
  } catch (...) {
    return nullptr;
  }
}

// The constant FQNs of the package, '\n'-separated (malloc'd), or null on error.
char* bt_aoti_constant_fqns(void* h, char** err) {
  try {
    auto names = loader_of(h)->get_constant_fqns();
    std::string out;
    for (size_t i = 0; i < names.size(); i++) {
      if (i) out.push_back('\n');
      out += names[i];
    }
    return dup_err(out);
  } catch (const std::exception& e) {
    *err = dup_err(e.what());
    return nullptr;
  }
}

// The runner's container handle and model library (protected members; read through a
// pointer to member named from a derived class, which needs no instance of it).
struct RunnerPeek : torch::inductor::AOTIModelContainerRunner {
  static AOTInductorModelContainerHandle container(torch::inductor::AOTIModelContainerRunner* r) {
    return r->*(&RunnerPeek::container_handle_);
  }
  static at::DynamicLibrary* library(torch::inductor::AOTIModelContainerRunner* r) {
    return (r->*(&RunnerPeek::model_so_)).get();
  }
};

// A dtype as safetensors spells it (`F32`, `F16`, `BF16`, ...), else torch's own name.
static std::string dtype_name(c10::ScalarType t) {
  switch (t) {
    case c10::ScalarType::Float: return "F32";
    case c10::ScalarType::Half: return "F16";
    case c10::ScalarType::BFloat16: return "BF16";
    case c10::ScalarType::Double: return "F64";
    case c10::ScalarType::Long: return "I64";
    case c10::ScalarType::Int: return "I32";
    case c10::ScalarType::Short: return "I16";
    case c10::ScalarType::Char: return "I8";
    case c10::ScalarType::Byte: return "U8";
    case c10::ScalarType::Bool: return "BOOL";
    default: return c10::toString(t);
  }
}

// What a bind calls in the model library (C ABI, so the Windows packages' other STL does not
// matter). The last two are null in a library without them.
struct Native {
  decltype(&AOTInductorModelContainerUpdateUserManagedConstantBufferPairs) bind;
  decltype(&AOTInductorGetLastError) last_error;
  decltype(&AOTInductorModelContainerExtractConstantsMapEntries) entries;
};

static void* optional_sym(at::DynamicLibrary* lib, const char* name) {
  try {
    return lib->sym(name);
  } catch (...) {
    return nullptr;
  }
}

static Native native_of(at::DynamicLibrary* lib) {
  Native n;
  n.bind = reinterpret_cast<decltype(n.bind)>(
      lib->sym("AOTInductorModelContainerUpdateUserManagedConstantBufferPairs"));
  n.last_error =
      reinterpret_cast<decltype(n.last_error)>(optional_sym(lib, "AOTInductorGetLastError"));
  n.entries = reinterpret_cast<decltype(n.entries)>(
      optional_sym(lib, "AOTInductorModelContainerExtractConstantsMapEntries"));
  return n;
}

// Whether the container of a package compiled by torch `version` (its `bunko.torch`
// metadata; null when it has none) leaves the tensor handles of its bound constants behind.
// Who deletes them is decided by code compiled into the package, not by this pack: torch
// 2.13 and 2.14 keep them in a `MaybeOwningAtenTensorHandle(handle, user_managed=true)`,
// which never deletes them; from 2.15 on a `RAIIAtenTensorHandle` deletes them with the
// container, and taking them over would free them twice. Any other version, or none: left
// alone, a leak and never a double free.
static bool leaves_bound_handles(const char* version) {
  return version && (std::strncmp(version, "2.13.", 5) == 0 ||
                     std::strncmp(version, "2.14.", 5) == 0);
}

// The package's `bunko.torch` metadata, or "" when it has none or it cannot be read.
static std::string torch_of(Package* p) {
  try {
    auto meta = p->loader->get_metadata();
    auto it = meta.find("bunko.torch");
    return it == meta.end() ? std::string() : it->second;
  } catch (...) {
    return std::string();
  }
}

// Takes over the tensor handles the container made for its `n` bound constants, when the
// package was compiled by a torch that leaves them behind (`leaves_bound_handles`, of
// `torch`: the package's version, null when unknown).
//
// AOTInductor's user-managed constants take a new tensor handle on each constant
// (`aoti_torch_new_tensor_handle`); in torch 2.13/2.14 nothing deletes it: every load left
// one tensor object per weight behind, each holding a reference to the weight. The
// container names them here, and `~Package` deletes them after the container.
//
// Only when it names exactly the constants bound: anything else (a constant the library
// owns itself, a library without this entry point) is left alone, which leaks as before.
static void own_bound_handles(Package* p, const Native& lib,
                              AOTInductorModelContainerHandle container, size_t n,
                              const char* torch) {
  if (!leaves_bound_handles(torch)) return;
  const AOTInductorConstantMapEntry* entries = nullptr;
  size_t count = 0;
  if (!lib.entries || lib.entries(container, &entries, &count, false) != AOTI_RUNTIME_SUCCESS)
    return;
  if (count != n) return;
  std::vector<AtenTensorHandle> bound;
  bound.reserve(n);
  for (size_t i = 0; i < n; i++) bound.push_back(entries[i].handle);
  p->bound = std::move(bound);
}

// Binds the package's constants to caller-owned tensors, given by original FQN (no copy:
// the caller keeps them alive as long as the package). Returns 0, or -1 with `err`.
//
// Every tensor must have the dtype the package compiled its constant as: the model
// library reads the bound memory as that dtype without checking (an F32 tensor bound to
// an F16 constant, e.g. an fp16 package from a pack that does not cast the weights,
// would read garbage), so a mismatch is refused here with the constant named.
//
// Through the model library's C-ABI `AOTInductorModelContainerUpdateUserManagedConstant
// BufferPairs` (name -> AtenTensorHandle pairs, keyed by the container's internal constant
// names), never libtorch's `load_constants`: that hands the library a
// `std::unordered_map*`, which a Windows package (MinGW/libc++, cross-built) reads with the
// wrong STL layout. One path on every platform; the same tensors are bound either way.
//
// A failure in the model library (an exception out of it as well) leaves the count of handles
// unknown for good, and nothing looks at the container's handles afterwards: it may have made
// some that its map does not name, and one it could not make is an uninitialised pointer.
//
// `stand_in` (tests): called in place of the model library's functions.
//
// `torch_as` (tests): the package's torch version as `own_bound_handles` sees it, in place
// of its metadata (null: none).
static int load_constants(void* h, const char** fqns, at::Tensor** tensors, int n,
                          const Native* stand_in, std::optional<const char*> torch_as,
                          char** err) {
  try {
    auto* runner = loader_of(h)->get_runner();
    if (!runner) {
      *err = dup_err("the package has no runner");
      return -1;
    }
    std::unordered_map<std::string, at::Tensor*> by_fqn;
    by_fqn.reserve(n);
    for (int i = 0; i < n; i++) by_fqn.emplace(fqns[i], tensors[i]);
    const auto names = runner->getConstantNamesToOriginalFQNs();
    const auto dtypes = runner->getConstantNamesToDtypes();
    std::vector<AOTInductorConstantMapEntry> pairs;
    pairs.reserve(names.size());
    for (const auto& kv : names) {
      auto it = by_fqn.find(kv.second);
      if (it == by_fqn.end()) {
        *err = dup_err("no tensor for constant " + kv.second + " (" + kv.first + ")");
        return -1;
      }
      auto want = dtypes.find(kv.first);
      if (want == dtypes.end()) {
        *err = dup_err("the package names no dtype for constant " + kv.second + " (" +
                       kv.first + ")");
        return -1;
      }
      const auto wanted = static_cast<c10::ScalarType>(want->second);
      const auto got = it->second->scalar_type();
      if (got != wanted) {
        *err = dup_err("constant " + kv.second + " is " + dtype_name(got) +
                       ", the package wants " + dtype_name(wanted));
        return -1;
      }
      // `names` outlives the call: its keys back the pairs' names.
      pairs.push_back({kv.first.c_str(), reinterpret_cast<AtenTensorHandle>(it->second)});
    }
    auto* lib = RunnerPeek::library(runner);
    auto container = RunnerPeek::container(runner);
    if (!lib || !container) {
      *err = dup_err("the package's model library is not loaded");
      return -1;
    }
    const Native native = stand_in ? *stand_in : native_of(lib);
    struct Attempt {
      bool done = false;
      ~Attempt() {
        if (!done) handles_unknown = true;
      }
    } attempt;
    if (native.bind(container, pairs.data(), pairs.size(), false, true) != AOTI_RUNTIME_SUCCESS) {
      // First of all: the library's next call clears it.
      const char* m = nullptr;
      const bool said = native.last_error && native.last_error(&m) == AOTI_RUNTIME_SUCCESS;
      std::string msg = "binding " + std::to_string(pairs.size()) + " constants failed";
      if (said && m && *m) msg += std::string(": ") + m;
      *err = dup_err(msg);
      return -1;
    }
    attempt.done = true;
    live_handles += (int64_t)pairs.size();
    const std::string version = torch_as ? std::string() : torch_of((Package*)h);
    const char* torch = torch_as ? *torch_as : version.empty() ? nullptr : version.c_str();
    own_bound_handles((Package*)h, native, container, pairs.size(), torch);
    return 0;
  } catch (const std::exception& e) {
    *err = dup_err(e.what());
    return -1;
  } catch (...) {
    *err = dup_err("unknown C++ exception while binding constants");
    return -1;
  }
}

int bt_aoti_load_constants(void* h, const char** fqns, at::Tensor** tensors, int n, char** err) {
  return load_constants(h, fqns, tensors, n, nullptr, std::nullopt, err);
}

// Tests: `bt_aoti_load_constants` with the package taken as compiled by torch `torch` (null:
// a package without the metadata).
int bt_aoti_load_constants_as(void* h, const char** fqns, at::Tensor** tensors, int n,
                              const char* torch, char** err) {
  return load_constants(h, fqns, tensors, n, nullptr, torch, err);
}

// Tests: a model library that makes one handle and then fails, by its status or (`throws`)
// with an exception, before its map names the handle. Asked for its handles after that, it
// ends the process.
static AOTIRuntimeError one_handle(AOTInductorModelContainerHandle,
                                   const AOTInductorConstantMapEntry* pairs, size_t, bool, bool) {
  AtenTensorHandle made;
  aoti_torch_new_tensor_handle(pairs[0].handle, &made);
  return AOTI_RUNTIME_FAILURE;
}
static AOTIRuntimeError one_handle_throws(AOTInductorModelContainerHandle c,
                                          const AOTInductorConstantMapEntry* pairs, size_t n,
                                          bool, bool) {
  one_handle(c, pairs, n, false, true);
  throw std::runtime_error("stand-in: no memory for the map");
}
static AOTIRuntimeError stand_in_error(const char** m) {
  *m = "stand-in: no memory for the map";
  return AOTI_RUNTIME_SUCCESS;
}
static AOTIRuntimeError no_entries(AOTInductorModelContainerHandle,
                                   const AOTInductorConstantMapEntry**, size_t*, bool) {
  std::abort();
}

int bt_aoti_fail_constants(void* h, const char** fqns, at::Tensor** tensors, int n, int throws,
                           char** err) {
  const Native stand_in{throws ? one_handle_throws : one_handle, stand_in_error, no_entries};
  return load_constants(h, fqns, tensors, n, &stand_in, std::nullopt, err);
}

// Frees the data of `t`'s storage now, whatever else still references that storage.
//
// For weights bound with `bt_aoti_load_constants`, once no package uses them. Normally the
// caller's tensor is the last reference by then (`~Package` deletes the model library's
// handles). Where a package's handles could not be taken over (`own_bound_handles`) they
// keep pointing at an empty storage instead of a full copy of the weights (VRAM on a GPU,
// RAM on the CPU).
void bt_tensor_release_storage(at::Tensor* t) {
  try {
    if (t && t->defined() && t->has_storage()) t->storage().unsafeGetStorageImpl()->reset();
  } catch (...) {
  }
}

// The packages and the tensor handles alive in this process (-1: not known).
void bt_aoti_live(int64_t* packages, int64_t* handles) {
  *packages = live_packages;
  *handles = handles_unknown ? -1 : live_handles.load();
}

// How many references the tensor object behind `t` has, `t` itself included (tests).
int64_t bt_tensor_refs(at::Tensor* t) { return t && t->defined() ? (int64_t)t->use_count() : 0; }

// Turns TF32 off for cuDNN convolutions and for matmuls (libtorch allows it for cuDNN by
// default on Ampere and newer, which changes fp32 results). Process-wide; a no-op on the
// CPU. The legacy setters: torch 2.13 keeps them, and they set the new per-backend
// precisions too (cuBLAS: "highest").
void bt_aoti_tf32_off() {
  try {
    auto& ctx = at::globalContext();
    ctx.setAllowTF32CuDNN(false);
    ctx.setAllowTF32CuBLAS(false);
  } catch (...) {
  }
}

// Bounds libtorch's cache of convolutions prepared for cuDNN, one per thread that runs
// them: `limit` entries. Read once, at the first convolution; a value the user set is kept.
// Windows only (elsewhere this could race a thread that reads the environment): through
// libtorch, because its C runtime need not be ours there.
void bt_bound_cudnn_cache(const char* limit) {
  try {
    c10::utils::set_env("TORCH_CUDNN_V8_API_LRU_CACHE_LIMIT", limit, /*overwrite=*/false);
  } catch (...) {
  }
}

// Which TF32 uses libtorch allows: bit 0 cuDNN, bit 1 matmul (cuBLAS); -1 on error.
int bt_aoti_tf32_state() {
  try {
    auto& ctx = at::globalContext();
    return (ctx.allowTF32CuDNN() ? 1 : 0) | (ctx.allowTF32CuBLAS() ? 2 : 0);
  } catch (...) {
    return -1;
  }
}

// Returns the number of outputs written to `outs` (<= max_out), -1 on error.
int bt_aoti_run(void* h, at::Tensor** ins, int n_in, at::Tensor** outs, int max_out, char** err) {
  try {
    std::vector<at::Tensor> in;
    in.reserve(n_in);
    for (int i = 0; i < n_in; i++) in.push_back(*ins[i]);
    auto out = loader_of(h)->run(in);
    if ((int)out.size() > max_out) {
      *err = dup_err("too many outputs");
      return -1;
    }
    // Dense first (AOTI may hand back a non-dense layout, e.g. a paddle prefill KV of
    // strides (10240,128,256,1), while the next graph assumes the example strides),
    // then hand them over: a throw while copying leaves nothing allocated in `outs`.
    for (auto& t : out)
      if (!t.is_contiguous()) t = t.contiguous();
    for (size_t i = 0; i < out.size(); i++) outs[i] = new at::Tensor(std::move(out[i]));
    return (int)out.size();
  } catch (const std::exception& e) {
    *err = dup_err(e.what());
    return -1;
  } catch (...) {
    *err = dup_err("unknown C++ exception while running");
    return -1;
  }
}
}
