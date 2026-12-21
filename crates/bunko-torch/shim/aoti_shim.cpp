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
#include <string>
#include <unordered_map>
#include <vector>

// What the packages hold now (`bt_aoti_live`): packages, and tensor handles made for the
// constants bound to them. A bind counts one for each constant, so one that is not taken
// over (`own_bound_handles`) stays in the count for good, as it does in memory. After a
// bind that failed half way the handles are not known any more (`handles_unknown`).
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

// The tensor handles the container holds for its constants, by the container's own order
// (borrowed pointers, C ABI, so the Windows packages' other STL does not matter). False:
// the model library cannot say.
static bool container_handles(at::DynamicLibrary* lib, AOTInductorModelContainerHandle container,
                              std::vector<AtenTensorHandle>* out) {
  try {
    using EntriesFn = decltype(&AOTInductorModelContainerExtractConstantsMapEntries);
    auto entries_of = reinterpret_cast<EntriesFn>(
        lib->sym("AOTInductorModelContainerExtractConstantsMapEntries"));
    const AOTInductorConstantMapEntry* entries = nullptr;
    size_t count = 0;
    if (entries_of(container, &entries, &count, false) != AOTI_RUNTIME_SUCCESS) return false;
    out->clear();
    out->reserve(count);
    for (size_t i = 0; i < count; i++) out->push_back(entries[i].handle);
    return true;
  } catch (...) {
    return false;
  }
}

// Takes over the tensor handles the container made for its `n` bound constants.
//
// AOTInductor's user-managed constants (`MaybeOwningAtenTensorHandle(handle,
// user_managed=true)`, torch 2.13/2.14) take a new tensor handle on each constant
// (`aoti_torch_new_tensor_handle`) and never delete it: every load left one tensor object
// per weight behind, each holding a reference to the weight. The container names them
// here, and `~Package` deletes them after the container.
//
// Only when it names exactly the constants bound: anything else (a constant the library
// owns itself, a library without this entry point) is left alone, which leaks as before.
static void own_bound_handles(Package* p, at::DynamicLibrary* lib,
                              AOTInductorModelContainerHandle container, size_t n) {
  std::vector<AtenTensorHandle> bound;
  if (container_handles(lib, container, &bound) && bound.size() == n) p->bound = std::move(bound);
}

// A bind failed inside the model library, which puts the handles in one after another: it
// may have made some. When the container holds exactly what it held `before` (null: that is
// not known), it made none (a new one never equals the one it replaces, which is still
// alive then). Otherwise the count is not known any more. None is deleted: a handle that
// libtorch could not make (no memory, the likely reason to be here) is in the container as
// an uninitialised pointer, which looks like a new one.
static void after_failed_bind(at::DynamicLibrary* lib, AOTInductorModelContainerHandle container,
                              const std::vector<AtenTensorHandle>* before) {
  std::vector<AtenTensorHandle> now;
  if (!before || !container_handles(lib, container, &now) || now != *before)
    handles_unknown = true;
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
// `fail_after` >= 0 (tests): as if the model library failed once it had put that many in.
static int load_constants(void* h, const char** fqns, at::Tensor** tensors, int n, int fail_after,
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
    using PairsFn = decltype(&AOTInductorModelContainerUpdateUserManagedConstantBufferPairs);
    auto bind = reinterpret_cast<PairsFn>(
        lib->sym("AOTInductorModelContainerUpdateUserManagedConstantBufferPairs"));
    std::vector<AtenTensorHandle> before;
    const bool known = container_handles(lib, container, &before);
    AOTIRuntimeError rc;
    if (fail_after < 0) {
      rc = bind(container, pairs.data(), pairs.size(), false, true);
    } else {
      if (fail_after > 0)
        bind(container, pairs.data(), std::min<size_t>(fail_after, pairs.size()), false, false);
      rc = AOTI_RUNTIME_FAILURE;
    }
    if (rc != AOTI_RUNTIME_SUCCESS) {
      after_failed_bind(lib, container, known ? &before : nullptr);
      std::string msg = "binding " + std::to_string(pairs.size()) + " constants failed";
      try {
        using LastErrorFn = decltype(&AOTInductorGetLastError);
        auto last = reinterpret_cast<LastErrorFn>(lib->sym("AOTInductorGetLastError"));
        const char* m = nullptr;
        if (last(&m) == AOTI_RUNTIME_SUCCESS && m && *m) msg += std::string(": ") + m;
      } catch (...) {
      }
      *err = dup_err(msg);
      return -1;
    }
    live_handles += (int64_t)pairs.size();
    own_bound_handles((Package*)h, lib, container, pairs.size());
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
  return load_constants(h, fqns, tensors, n, -1, err);
}

// A bind that fails after `fail_after` constants (tests).
int bt_aoti_fail_constants(void* h, const char** fqns, at::Tensor** tensors, int n, int fail_after,
                           char** err) {
  return load_constants(h, fqns, tensors, n, fail_after, err);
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
