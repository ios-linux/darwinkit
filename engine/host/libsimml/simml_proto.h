// Wave T (E15 / FEAT-T-ML): Shared wire protocol between guest `libsimml.dylib` (inside iOS Simulator)
// and host `darwinkit-mlrt` inference daemon.
// Byte layout is little-endian and ABI-locked with `engine/linux/mlrt/src/proto.rs`.
#ifndef DARWINKIT_SIMML_PROTO_H
#define DARWINKIT_SIMML_PROTO_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SIMML_MAGIC            0x4C4D4B44u /* "DKML" */
#define SIMML_PROTO_VERSION    1u
#define SIMML_MAX_PAYLOAD_LEN  (64u * 1024u * 1024u)
#define SIMML_MAX_TENSORS      16u
#define SIMML_MAX_DIMS         4u

enum SimmlOp {
    SIMML_OP_PING             = 1,
    SIMML_OP_ARENA_REGISTER   = 2, /* payload: SimmlArenaRegReq + 1 SCM_RIGHTS memfd */
    SIMML_OP_ARENA_UNREGISTER = 3, /* payload: SimmlArenaUnregReq */
    SIMML_OP_MODEL_LOAD       = 4, /* payload: SimmlModelLoadReq + UTF-8 path/spec */
    SIMML_OP_MODEL_UNLOAD     = 5, /* payload: SimmlModelUnloadReq */
    SIMML_OP_INFER            = 6, /* payload: SimmlInferReq + inputs + outputs (+ optional SCM_RIGHTS IOSurface fd) */
    SIMML_OP_LLM_GENERATE     = 7, /* payload: SimmlLlmReq + prompt + GBNF/JSON schema */
};

enum SimmlStatus {
    SIMML_OK                   =  0,
    SIMML_ERR_UNSUPPORTED      = -1, /* fail-closed: guest falls back to Apple CPU CoreML */
    SIMML_ERR_INVALID_ARG      = -2,
    SIMML_ERR_NOT_FOUND        = -3,
    SIMML_ERR_IO               = -4,
    SIMML_ERR_MODEL_NOT_READY  = -5, /* FoundationModels fail-closed when no local GGUF/llama runtime */
    SIMML_ERR_GRAMMAR_REJECTED = -6,
};

enum SimmlBufKind {
    SIMML_BUF_ARENA  = 1, /* offset inside a registered MAP_SHARED memfd arena (zero-copy!) */
    SIMML_BUF_SCM_FD = 2, /* per-call SCM_RIGHTS memfd (zero-copy CVPixelBuffer IOSurface!) */
    SIMML_BUF_INLINE = 3, /* inline payload bytes following descriptors (small metadata tensors) */
};

enum SimmlDType {
    SIMML_DTYPE_FP32            = 1,
    SIMML_DTYPE_FP16            = 2,
    SIMML_DTYPE_INT32           = 3,
    SIMML_DTYPE_INT64           = 4,
    SIMML_DTYPE_UINT8           = 5,
    SIMML_DTYPE_BGRA8_IOSURFACE = 6,
};

enum SimmlBackendId {
    SIMML_BACKEND_CPU_SIMD     = 1,
    SIMML_BACKEND_ONNX_RUNTIME = 2,
    SIMML_BACKEND_VULKAN       = 3,
    SIMML_BACKEND_DIRECTML     = 4,
};

/* 24-byte fixed frame header. */
typedef struct SimmlHeader {
    uint32_t magic;
    uint16_t version;
    uint16_t op;
    uint64_t seq;
    uint32_t payload_len;
    int32_t  status;
} SimmlHeader;

/* SIMML_OP_PING response (24 bytes). */
typedef struct SimmlPingResp {
    uint32_t backend_id;
    uint32_t caps_mask;      /* bit 0: zero-copy memfd, bit 1: fp16, bit 2: bgra8 iosurface, bit 3: llama.cpp */
    uint64_t max_arena_bytes;
    uint64_t proto_flags;
} SimmlPingResp;

/* SIMML_OP_ARENA_REGISTER request (24 bytes) + 1 SCM_RIGHTS memfd. */
typedef struct SimmlArenaRegReq {
    uint32_t arena_id;
    uint32_t flags;
    uint64_t fd_offset;
    uint64_t byte_len;
} SimmlArenaRegReq;

/* SIMML_OP_ARENA_UNREGISTER request (8 bytes). */
typedef struct SimmlArenaUnregReq {
    uint32_t arena_id;
    uint32_t reserved;
} SimmlArenaUnregReq;

/* SIMML_OP_MODEL_LOAD request header (16 bytes) followed by `spec_len` UTF-8 bytes. */
typedef struct SimmlModelLoadReq {
    uint32_t flags;       /* bit 0: path on disk, bit 1: builtin/spec id, bit 2: inline .dkml graph bytes */
    uint32_t spec_len;
    uint64_t reserved;
} SimmlModelLoadReq;

/* SIMML_OP_MODEL_LOAD response (16 bytes). */
typedef struct SimmlModelLoadResp {
    uint32_t model_id;
    uint32_t backend_id;
    uint32_t input_count;
    uint32_t output_count;
} SimmlModelLoadResp;

/* SIMML_OP_MODEL_UNLOAD request (8 bytes). */
typedef struct SimmlModelUnloadReq {
    uint32_t model_id;
    uint32_t reserved;
} SimmlModelUnloadReq;

/* 64-byte tensor descriptor. */
typedef struct SimmlTensorDesc {
    uint32_t kind;        /* enum SimmlBufKind */
    uint32_t dtype;       /* enum SimmlDType */
    uint32_t arena_id;    /* valid when kind == SIMML_BUF_ARENA */
    uint32_t ndim;        /* 1..4 */
    uint64_t offset;      /* byte offset inside arena, SCM_RIGHTS fd, or inline data block */
    uint64_t byte_len;
    uint32_t shape[SIMML_MAX_DIMS];
    uint32_t strides[SIMML_MAX_DIMS];
} SimmlTensorDesc;

/* SIMML_OP_INFER request header (16 bytes) followed by `num_inputs` + `num_outputs` SimmlTensorDesc
 * and any inline tensor bytes. */
typedef struct SimmlInferReq {
    uint32_t model_id;
    uint32_t num_inputs;
    uint32_t num_outputs;
    uint32_t flags;
} SimmlInferReq;

/* SIMML_OP_INFER response header (16 bytes) followed by any inline output bytes. */
typedef struct SimmlInferResp {
    uint64_t exec_ns;
    uint32_t backend_id;
    uint32_t inline_bytes;
} SimmlInferResp;

/* SIMML_OP_LLM_GENERATE header (16 bytes) followed by `prompt_len` + `schema_len` UTF-8 bytes. */
typedef struct SimmlLlmReq {
    uint32_t prompt_len;
    uint32_t schema_len;
    uint32_t max_tokens;
    uint32_t flags; /* bit 0: enforce @Generable GBNF schema */
} SimmlLlmReq;

#ifdef __cplusplus
}
#endif

#endif /* DARWINKIT_SIMML_PROTO_H */
