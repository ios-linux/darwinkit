//! Tier-1 SPIR-V 1.3 binary emitter and structural validator for standard Metal shaders.
//!
//! Emits spec-valid Vulkan 1.1 / SPIR-V 1.3 modules with properly ordered sections:
//! Capabilities -> ExtInstImport -> MemoryModel -> EntryPoint -> ExecutionMode ->
//! Debug Names -> Decorations -> Types/Constants/Globals -> Functions.
//! Never silently miscompiles unsupported constructs: any unsupported feature returns
//! `CompileError::Tier2Required` (CLI exit 42) for clean fallback to Tier-2 Apple `metal`.

use crate::msl::{
    AddrSpace, Attr, BinOp, CompileError, EntryPoint, Expr, MslModule, MslType, ScalarKind, Stmt,
};
use crate::mtlb::{ShaderStage, SPIRV_MAGIC};
use std::collections::HashMap;

// SPIR-V opcodes
const OP_NAME: u16 = 5;
const OP_MEMBER_NAME: u16 = 6;
const OP_EXT_INST_IMPORT: u16 = 11;
const OP_MEMORY_MODEL: u16 = 14;
const OP_ENTRY_POINT: u16 = 15;
const OP_EXECUTION_MODE: u16 = 16;
const OP_CAPABILITY: u16 = 17;
const OP_TYPE_VOID: u16 = 19;
const OP_TYPE_BOOL: u16 = 20;
const OP_TYPE_INT: u16 = 21;
const OP_TYPE_FLOAT: u16 = 22;
const OP_TYPE_VECTOR: u16 = 23;
const OP_TYPE_IMAGE: u16 = 25;
const OP_TYPE_SAMPLER: u16 = 26;
const OP_TYPE_SAMPLED_IMAGE: u16 = 27;
const OP_TYPE_RUNTIME_ARRAY: u16 = 29;
const OP_TYPE_STRUCT: u16 = 30;
const OP_TYPE_POINTER: u16 = 32;
const OP_TYPE_FUNCTION: u16 = 33;
const OP_CONSTANT_TRUE: u16 = 41;
const OP_CONSTANT_FALSE: u16 = 42;
const OP_CONSTANT: u16 = 43;
const OP_CONSTANT_COMPOSITE: u16 = 44;
const OP_FUNCTION: u16 = 54;
const OP_FUNCTION_END: u16 = 56;
const OP_VARIABLE: u16 = 59;
const OP_LOAD: u16 = 61;
const OP_STORE: u16 = 62;
const OP_ACCESS_CHAIN: u16 = 65;
const OP_DECORATE: u16 = 71;
const OP_MEMBER_DECORATE: u16 = 72;
const OP_VECTOR_SHUFFLE: u16 = 79;
const OP_COMPOSITE_CONSTRUCT: u16 = 80;
const OP_COMPOSITE_EXTRACT: u16 = 81;
const OP_SAMPLED_IMAGE: u16 = 86;
const OP_IMAGE_SAMPLE_IMPLICIT_LOD: u16 = 87;
const OP_IMAGE_SAMPLE_EXPLICIT_LOD: u16 = 88;
const OP_IMAGE_WRITE: u16 = 99;
const OP_CONVERT_F_TO_U: u16 = 109;
const OP_CONVERT_F_TO_S: u16 = 110;
const OP_CONVERT_S_TO_F: u16 = 111;
const OP_CONVERT_U_TO_F: u16 = 112;
const OP_BITCAST: u16 = 124;
const OP_S_NEGATE: u16 = 126;
const OP_F_NEGATE: u16 = 127;
const OP_I_ADD: u16 = 128;
const OP_F_ADD: u16 = 129;
const OP_I_SUB: u16 = 130;
const OP_F_SUB: u16 = 131;
const OP_I_MUL: u16 = 132;
const OP_F_MUL: u16 = 133;
const OP_U_DIV: u16 = 134;
const OP_S_DIV: u16 = 135;
const OP_F_DIV: u16 = 136;
const OP_LOGICAL_NOT: u16 = 168;
const OP_I_EQUAL: u16 = 170;
const OP_I_NOT_EQUAL: u16 = 171;
const OP_U_GREATER_THAN: u16 = 172;
const OP_S_GREATER_THAN: u16 = 173;
const OP_U_GREATER_THAN_EQUAL: u16 = 174;
const OP_S_GREATER_THAN_EQUAL: u16 = 175;
const OP_U_LESS_THAN: u16 = 176;
const OP_S_LESS_THAN: u16 = 177;
const OP_U_LESS_THAN_EQUAL: u16 = 178;
const OP_S_LESS_THAN_EQUAL: u16 = 179;
const OP_F_ORD_EQUAL: u16 = 180;
const OP_F_ORD_NOT_EQUAL: u16 = 182;
const OP_F_ORD_LESS_THAN: u16 = 184;
const OP_F_ORD_LESS_THAN_EQUAL: u16 = 186;
const OP_F_ORD_GREATER_THAN: u16 = 188;
const OP_F_ORD_GREATER_THAN_EQUAL: u16 = 190;
const OP_BITWISE_OR: u16 = 197;
const OP_BITWISE_AND: u16 = 199;
const OP_SELECTION_MERGE: u16 = 247;
const OP_LABEL: u16 = 248;
const OP_BRANCH: u16 = 249;
const OP_BRANCH_CONDITIONAL: u16 = 250;
const OP_RETURN: u16 = 253;

// SPIR-V enums
const CAP_SHADER: u32 = 1;
const CAP_STORAGE_IMAGE_WRITE_WITHOUT_FORMAT: u32 = 56;
const ADDRESSING_LOGICAL: u32 = 0;
const MEMORY_GLSL450: u32 = 1;
const EXEC_MODEL_VERTEX: u32 = 0;
const EXEC_MODEL_FRAGMENT: u32 = 4;
const EXEC_MODEL_GLCOMPUTE: u32 = 5;
const EXEC_MODE_ORIGIN_UPPER_LEFT: u32 = 7;
const EXEC_MODE_LOCAL_SIZE: u32 = 17;

const SC_UNIFORM_CONSTANT: u32 = 0;
const SC_INPUT: u32 = 1;
const SC_UNIFORM: u32 = 2;
const SC_OUTPUT: u32 = 3;
const SC_FUNCTION: u32 = 7;
const SC_STORAGE_BUFFER: u32 = 12;

const DEC_BLOCK: u32 = 2;
const DEC_ARRAY_STRIDE: u32 = 6;
const DEC_BUILTIN: u32 = 11;
const DEC_LOCATION: u32 = 30;
const DEC_BINDING: u32 = 33;
const DEC_DESCRIPTOR_SET: u32 = 34;
const DEC_OFFSET: u32 = 35;

const BUILTIN_POSITION: u32 = 0;
const BUILTIN_FRAG_COORD: u32 = 15;
const BUILTIN_WORKGROUP_ID: u32 = 26;
const BUILTIN_LOCAL_INVOCATION_ID: u32 = 27;
const BUILTIN_GLOBAL_INVOCATION_ID: u32 = 28;
const BUILTIN_VERTEX_INDEX: u32 = 42;
const BUILTIN_INSTANCE_INDEX: u32 = 43;

const DIM_2D: u32 = 1;
const IMAGE_OPERAND_LOD: u32 = 0x2;

#[derive(Debug, Clone)]
enum VarBinding {
    /// StorageBuffer holding a runtime array of `elem_ty` (from `device T* buf [[buffer(N)]]`).
    StorageArray { var_id: u32, elem_ty: SpirvTy },
    /// Uniform struct holding std140-aligned scalar/vector fields (`constant Params& p [[buffer(N)]]`).
    UniformStruct {
        var_id: u32,
        fields: Vec<(String, SpirvTy)>,
    },
    /// Uniform single value (`constant float4& c [[buffer(N)]]`).
    UniformValue { var_id: u32, val_ty: SpirvTy },
    /// Input variable (BuiltIn or Location).
    /// When `extract_components` is `Some(1)` or `Some(2)` and `val_ty == Vec3U`, narrows the
    /// loaded `uvec3` BuiltIn (`GlobalInvocationId`, etc.) to `uint` or `uvec2` to match the MSL param.
    Input { var_id: u32, val_ty: SpirvTy, extract_components: Option<u8> },
    /// Stage-in struct unpacked into location / BuiltIn input variables by field name.
    StageInStruct { fields: HashMap<String, (u32, SpirvTy)> },
    /// 2D texture uniform constant.
    Texture2D { var_id: u32, write: bool },
    /// Sampler uniform constant.
    Sampler { var_id: u32 },
    /// Function-scope local variable.
    Local { var_id: u32, val_ty: SpirvTy },
    /// Function-scope local struct represented as per-field local variables.
    LocalStruct { fields: HashMap<String, (u32, SpirvTy)> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SpirvTy {
    Bool,
    Float,
    Int,
    UInt,
    Vec2F,
    Vec3F,
    Vec4F,
    Vec2I,
    Vec3I,
    Vec4I,
    Vec2U,
    Vec3U,
    Vec4U,
}

impl SpirvTy {
    fn from_msl(ty: &MslType) -> Option<Self> {
        match ty {
            MslType::Scalar(ScalarKind::Float | ScalarKind::Half) => Some(Self::Float),
            MslType::Scalar(ScalarKind::Int) => Some(Self::Int),
            MslType::Scalar(ScalarKind::UInt) => Some(Self::UInt),
            MslType::Scalar(ScalarKind::Bool) => Some(Self::Bool),
            MslType::Vector(ScalarKind::Float | ScalarKind::Half, 2) => Some(Self::Vec2F),
            MslType::Vector(ScalarKind::Float | ScalarKind::Half, 3) => Some(Self::Vec3F),
            MslType::Vector(ScalarKind::Float | ScalarKind::Half, 4) => Some(Self::Vec4F),
            MslType::Vector(ScalarKind::Int, 2) => Some(Self::Vec2I),
            MslType::Vector(ScalarKind::Int, 3) => Some(Self::Vec3I),
            MslType::Vector(ScalarKind::Int, 4) => Some(Self::Vec4I),
            MslType::Vector(ScalarKind::UInt, 2) => Some(Self::Vec2U),
            MslType::Vector(ScalarKind::UInt, 3) => Some(Self::Vec3U),
            MslType::Vector(ScalarKind::UInt, 4) => Some(Self::Vec4U),
            _ => None,
        }
    }

    /// Converts an MSL type for buffer/uniform/stage_in/output shader interfaces.
    /// Rejects 16-bit `half` (must never be read as 32-bit `float`) and `bool` (illegal in
    /// SPIR-V interface blocks per `VUID-StandaloneSpirv-None-04651`), forcing Tier-2 fallback.
    fn from_msl_interface(ty: &MslType) -> Option<Self> {
        match ty {
            MslType::Scalar(ScalarKind::Half | ScalarKind::Bool)
            | MslType::Vector(ScalarKind::Half | ScalarKind::Bool, _) => None,
            _ => Self::from_msl(ty),
        }
    }

    /// std140 / MSL alignment in bytes for uniform struct members.
    fn std140_align(self) -> u32 {
        match self {
            Self::Bool | Self::Float | Self::Int | Self::UInt => 4,
            Self::Vec2F | Self::Vec2I | Self::Vec2U => 8,
            Self::Vec3F | Self::Vec3I | Self::Vec3U | Self::Vec4F | Self::Vec4I | Self::Vec4U => 16,
        }
    }

    /// Byte size of one value of this type in memory (MSL `sizeof(float3) == 16`, matching std140).
    fn byte_size(self) -> u32 {
        match self {
            Self::Bool | Self::Float | Self::Int | Self::UInt => 4,
            Self::Vec2F | Self::Vec2I | Self::Vec2U => 8,
            Self::Vec3F | Self::Vec3I | Self::Vec3U | Self::Vec4F | Self::Vec4I | Self::Vec4U => 16,
        }
    }

    /// ArrayStride in StorageBuffer arrays (rounded to alignment).
    fn array_stride(self) -> u32 {
        let a = self.std140_align();
        (self.byte_size() + a - 1) & !(a - 1)
    }

    fn is_float_like(self) -> bool {
        matches!(self, Self::Float | Self::Vec2F | Self::Vec3F | Self::Vec4F)
    }

    fn is_signed_int_like(self) -> bool {
        matches!(self, Self::Int | Self::Vec2I | Self::Vec3I | Self::Vec4I)
    }

    fn is_unsigned_int_like(self) -> bool {
        matches!(self, Self::UInt | Self::Vec2U | Self::Vec3U | Self::Vec4U)
    }

    fn is_int_like(self) -> bool {
        self.is_signed_int_like() || self.is_unsigned_int_like()
    }

    fn scalar_elem(self) -> Self {
        match self {
            Self::Bool => Self::Bool,
            Self::Float | Self::Vec2F | Self::Vec3F | Self::Vec4F => Self::Float,
            Self::Int | Self::Vec2I | Self::Vec3I | Self::Vec4I => Self::Int,
            Self::UInt | Self::Vec2U | Self::Vec3U | Self::Vec4U => Self::UInt,
        }
    }

    fn with_components(elem: Self, n: u8) -> Option<Self> {
        match (elem, n) {
            (e, 1) => Some(e),
            (Self::Float, 2) => Some(Self::Vec2F),
            (Self::Float, 3) => Some(Self::Vec3F),
            (Self::Float, 4) => Some(Self::Vec4F),
            (Self::Int, 2) => Some(Self::Vec2I),
            (Self::Int, 3) => Some(Self::Vec3I),
            (Self::Int, 4) => Some(Self::Vec4I),
            (Self::UInt, 2) => Some(Self::Vec2U),
            (Self::UInt, 3) => Some(Self::Vec3U),
            (Self::UInt, 4) => Some(Self::Vec4U),
            _ => None,
        }
    }

    fn components(self) -> u8 {
        match self {
            Self::Bool | Self::Float | Self::Int | Self::UInt => 1,
            Self::Vec2F | Self::Vec2I | Self::Vec2U => 2,
            Self::Vec3F | Self::Vec3I | Self::Vec3U => 3,
            Self::Vec4F | Self::Vec4I | Self::Vec4U => 4,
        }
    }
}

struct SpirvBuilder {
    next_id: u32,
    caps: Vec<u32>,
    ext_inst: Vec<u32>,
    entry_points: Vec<u32>,
    exec_modes: Vec<u32>,
    names: Vec<u32>,
    decorations: Vec<u32>,
    types_globals: Vec<u32>,
    functions: Vec<u32>,

    void_ty: u32,
    fn_void_ty: u32,
    ty_cache: HashMap<SpirvTy, u32>,
    ptr_cache: HashMap<(u32, u32), u32>,
    f32_consts: HashMap<u32, u32>,
    u32_consts: HashMap<u32, u32>,
    i32_consts: HashMap<i32, u32>,
    bool_true: Option<u32>,
    bool_false: Option<u32>,
    sampled_img_ty: Option<u32>,
    storage_img_ty: Option<u32>,
    sampler_ty: Option<u32>,
    combined_img_ty: Option<u32>,
    has_write_img_cap: bool,
}

impl SpirvBuilder {
    fn new() -> Self {
        let mut b = Self {
            next_id: 1,
            caps: Vec::new(),
            ext_inst: Vec::new(),
            entry_points: Vec::new(),
            exec_modes: Vec::new(),
            names: Vec::new(),
            decorations: Vec::new(),
            types_globals: Vec::new(),
            functions: Vec::new(),
            void_ty: 0,
            fn_void_ty: 0,
            ty_cache: HashMap::new(),
            ptr_cache: HashMap::new(),
            f32_consts: HashMap::new(),
            u32_consts: HashMap::new(),
            i32_consts: HashMap::new(),
            bool_true: None,
            bool_false: None,
            sampled_img_ty: None,
            storage_img_ty: None,
            sampler_ty: None,
            combined_img_ty: None,
            has_write_img_cap: false,
        };
        push_inst(&mut b.caps, OP_CAPABILITY, &[CAP_SHADER]);
        let glsl = b.alloc_id();
        let mut args = vec![glsl];
        encode_string(&mut args, "GLSL.std.450");
        push_inst(&mut b.ext_inst, OP_EXT_INST_IMPORT, &args);

        b.void_ty = b.alloc_id();
        push_inst(&mut b.types_globals, OP_TYPE_VOID, &[b.void_ty]);
        b.fn_void_ty = b.alloc_id();
        push_inst(
            &mut b.types_globals,
            OP_TYPE_FUNCTION,
            &[b.fn_void_ty, b.void_ty],
        );
        b
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn ty_id(&mut self, ty: SpirvTy) -> u32 {
        if let Some(&id) = self.ty_cache.get(&ty) {
            return id;
        }
        let id = match ty {
            SpirvTy::Bool => {
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_TYPE_BOOL, &[id]);
                id
            }
            SpirvTy::Float => {
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_TYPE_FLOAT, &[id, 32]);
                id
            }
            SpirvTy::Int => {
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_TYPE_INT, &[id, 32, 1]);
                id
            }
            SpirvTy::UInt => {
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_TYPE_INT, &[id, 32, 0]);
                id
            }
            SpirvTy::Vec2F | SpirvTy::Vec3F | SpirvTy::Vec4F => {
                let f = self.ty_id(SpirvTy::Float);
                let id = self.alloc_id();
                push_inst(
                    &mut self.types_globals,
                    OP_TYPE_VECTOR,
                    &[id, f, ty.components() as u32],
                );
                id
            }
            SpirvTy::Vec2I | SpirvTy::Vec3I | SpirvTy::Vec4I => {
                let s = self.ty_id(SpirvTy::Int);
                let id = self.alloc_id();
                push_inst(
                    &mut self.types_globals,
                    OP_TYPE_VECTOR,
                    &[id, s, ty.components() as u32],
                );
                id
            }
            SpirvTy::Vec2U | SpirvTy::Vec3U | SpirvTy::Vec4U => {
                let u = self.ty_id(SpirvTy::UInt);
                let id = self.alloc_id();
                push_inst(
                    &mut self.types_globals,
                    OP_TYPE_VECTOR,
                    &[id, u, ty.components() as u32],
                );
                id
            }
        };
        self.ty_cache.insert(ty, id);
        id
    }

    fn ptr_ty(&mut self, storage_class: u32, inner_ty_id: u32) -> u32 {
        if let Some(&id) = self.ptr_cache.get(&(storage_class, inner_ty_id)) {
            return id;
        }
        let id = self.alloc_id();
        push_inst(
            &mut self.types_globals,
            OP_TYPE_POINTER,
            &[id, storage_class, inner_ty_id],
        );
        self.ptr_cache.insert((storage_class, inner_ty_id), id);
        id
    }

    fn const_bool(&mut self, val: bool) -> u32 {
        if val {
            if let Some(id) = self.bool_true {
                return id;
            }
            let ty = self.ty_id(SpirvTy::Bool);
            let id = self.alloc_id();
            push_inst(&mut self.types_globals, OP_CONSTANT_TRUE, &[ty, id]);
            self.bool_true = Some(id);
            id
        } else {
            if let Some(id) = self.bool_false {
                return id;
            }
            let ty = self.ty_id(SpirvTy::Bool);
            let id = self.alloc_id();
            push_inst(&mut self.types_globals, OP_CONSTANT_FALSE, &[ty, id]);
            self.bool_false = Some(id);
            id
        }
    }

    fn const_u32(&mut self, val: u32) -> u32 {
        if let Some(&id) = self.u32_consts.get(&val) {
            return id;
        }
        let ty = self.ty_id(SpirvTy::UInt);
        let id = self.alloc_id();
        push_inst(&mut self.types_globals, OP_CONSTANT, &[ty, id, val]);
        self.u32_consts.insert(val, id);
        id
    }

    fn const_i32(&mut self, val: i32) -> u32 {
        if let Some(&id) = self.i32_consts.get(&val) {
            return id;
        }
        let ty = self.ty_id(SpirvTy::Int);
        let id = self.alloc_id();
        push_inst(&mut self.types_globals, OP_CONSTANT, &[ty, id, val as u32]);
        self.i32_consts.insert(val, id);
        id
    }

    fn const_f32(&mut self, val: f32) -> u32 {
        let bits = val.to_bits();
        if let Some(&id) = self.f32_consts.get(&bits) {
            return id;
        }
        let ty = self.ty_id(SpirvTy::Float);
        let id = self.alloc_id();
        push_inst(&mut self.types_globals, OP_CONSTANT, &[ty, id, bits]);
        self.f32_consts.insert(bits, id);
        id
    }

    fn zero_const(&mut self, ty: SpirvTy) -> u32 {
        match ty {
            SpirvTy::Bool => self.const_bool(false),
            SpirvTy::Float => self.const_f32(0.0),
            SpirvTy::Int => self.const_i32(0),
            SpirvTy::UInt => self.const_u32(0),
            other => {
                let elem_z = self.zero_const(other.scalar_elem());
                let tid = self.ty_id(other);
                let id = self.alloc_id();
                let mut ops = vec![tid, id];
                for _ in 0..other.components() {
                    ops.push(elem_z);
                }
                push_inst(&mut self.types_globals, OP_CONSTANT_COMPOSITE, &ops);
                id
            }
        }
    }

    fn sampled_image_2d_ty(&mut self) -> u32 {
        if let Some(id) = self.sampled_img_ty {
            return id;
        }
        let f = self.ty_id(SpirvTy::Float);
        let id = self.alloc_id();
        push_inst(&mut self.types_globals, OP_TYPE_IMAGE, &[id, f, DIM_2D, 0, 0, 0, 1, 0]);
        self.sampled_img_ty = Some(id);
        id
    }

    fn storage_image_2d_ty(&mut self) -> u32 {
        if let Some(id) = self.storage_img_ty {
            return id;
        }
        if !self.has_write_img_cap {
            push_inst(
                &mut self.caps,
                OP_CAPABILITY,
                &[CAP_STORAGE_IMAGE_WRITE_WITHOUT_FORMAT],
            );
            self.has_write_img_cap = true;
        }
        let f = self.ty_id(SpirvTy::Float);
        let id = self.alloc_id();
        push_inst(&mut self.types_globals, OP_TYPE_IMAGE, &[id, f, DIM_2D, 0, 0, 0, 2, 0]);
        self.storage_img_ty = Some(id);
        id
    }

    fn sampler_ty(&mut self) -> u32 {
        if let Some(id) = self.sampler_ty {
            return id;
        }
        let id = self.alloc_id();
        push_inst(&mut self.types_globals, OP_TYPE_SAMPLER, &[id]);
        self.sampler_ty = Some(id);
        id
    }

    fn combined_image_sampler_ty(&mut self) -> u32 {
        if let Some(id) = self.combined_img_ty {
            return id;
        }
        let img = self.sampled_image_2d_ty();
        let id = self.alloc_id();
        push_inst(&mut self.types_globals, OP_TYPE_SAMPLED_IMAGE, &[id, img]);
        self.combined_img_ty = Some(id);
        id
    }

    fn add_name(&mut self, id: u32, name: &str) {
        let mut args = vec![id];
        encode_string(&mut args, name);
        push_inst(&mut self.names, OP_NAME, &args);
    }

    fn add_member_name(&mut self, struct_id: u32, idx: u32, name: &str) {
        let mut args = vec![struct_id, idx];
        encode_string(&mut args, name);
        push_inst(&mut self.names, OP_MEMBER_NAME, &args);
    }

    fn finish(self) -> Vec<u8> {
        let mut words = Vec::new();
        words.push(SPIRV_MAGIC);
        words.push(0x0001_0300); // SPIR-V 1.3
        words.push(0x0044_4B01); // DarwinKit metalc generator
        words.push(self.next_id);
        words.push(0); // schema

        words.extend_from_slice(&self.caps);
        words.extend_from_slice(&self.ext_inst);
        push_inst(&mut words, OP_MEMORY_MODEL, &[ADDRESSING_LOGICAL, MEMORY_GLSL450]);
        words.extend_from_slice(&self.entry_points);
        words.extend_from_slice(&self.exec_modes);
        words.extend_from_slice(&self.names);
        words.extend_from_slice(&self.decorations);
        words.extend_from_slice(&self.types_globals);
        words.extend_from_slice(&self.functions);

        let mut bytes = Vec::with_capacity(words.len() * 4);
        for w in words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        bytes
    }
}

fn push_inst(out: &mut Vec<u32>, opcode: u16, operands: &[u32]) {
    let word_count = (1 + operands.len()) as u32;
    out.push((word_count << 16) | (opcode as u32));
    out.extend_from_slice(operands);
}

fn encode_string(out: &mut Vec<u32>, s: &str) {
    let bytes = s.as_bytes();
    let total = bytes.len() + 1; // NUL-terminated
    let words = total.div_ceil(4);
    for w in 0..words {
        let mut buf = [0u8; 4];
        for (j, slot) in buf.iter_mut().enumerate() {
            let idx = w * 4 + j;
            if idx < bytes.len() {
                *slot = bytes[idx];
            }
        }
        out.push(u32::from_le_bytes(buf));
    }
}

/// Emits a complete, spec-validated SPIR-V 1.3 binary for one MSL entry point.
pub fn emit_entry_point(module: &MslModule, entry: &EntryPoint) -> Result<Vec<u8>, CompileError> {
    let mut b = SpirvBuilder::new();
    let mut vars: HashMap<String, VarBinding> = HashMap::new();
    let mut interface_ids: Vec<u32> = Vec::new();
    let mut out_vars: Vec<(String, u32, SpirvTy)> = Vec::new();
    let mut return_out_var: Option<(u32, SpirvTy)> = None;

    // 1. Declare interface globals for parameters.
    let mut next_input_loc: u32 = 0;
    for param in &entry.params {
        match &param.attr {
            Some(Attr::Buffer(binding)) => {
                if param.addr_space == AddrSpace::Constant {
                    if let MslType::Struct(sname) = &param.ty {
                        let sdef = module.structs.get(sname).ok_or_else(|| {
                            CompileError::Tier2Required {
                                feature: format!("struct '{sname}'"),
                                reason: format!("unknown constant struct '{sname}'"),
                            }
                        })?;
                        let mut member_tys = Vec::new();
                        let mut fields = Vec::new();
                        let struct_id = b.alloc_id();
                        let mut offset = 0u32;
                        for (idx, field) in sdef.fields.iter().enumerate() {
                            let sty = SpirvTy::from_msl_interface(&field.ty).ok_or_else(|| {
                                CompileError::Tier2Required {
                                    feature: format!("struct field '{}.{}'", sname, field.name),
                                    reason: "half/bool/nested uniform struct field type requires Tier-2 Metal".into(),
                                }
                            })?;
                            let align = sty.std140_align();
                            offset = (offset + align - 1) & !(align - 1);
                            member_tys.push(b.ty_id(sty));
                            push_inst(
                                &mut b.decorations,
                                OP_MEMBER_DECORATE,
                                &[struct_id, idx as u32, DEC_OFFSET, offset],
                            );
                            b.add_member_name(struct_id, idx as u32, &field.name);
                            offset += sty.byte_size();
                            fields.push((field.name.clone(), sty));
                        }
                        let mut sop = vec![struct_id];
                        sop.extend_from_slice(&member_tys);
                        push_inst(&mut b.types_globals, OP_TYPE_STRUCT, &sop);
                        push_inst(&mut b.decorations, OP_DECORATE, &[struct_id, DEC_BLOCK]);
                        let ptr = b.ptr_ty(SC_UNIFORM, struct_id);
                        let var_id = b.alloc_id();
                        push_inst(&mut b.types_globals, OP_VARIABLE, &[ptr, var_id, SC_UNIFORM]);
                        push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_DESCRIPTOR_SET, 0]);
                        push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_BINDING, *binding]);
                        b.add_name(var_id, &param.name);
                        vars.insert(param.name.clone(), VarBinding::UniformStruct { var_id, fields });
                    } else if param.is_ptr_or_ref {
                        let elem_ty = SpirvTy::from_msl_interface(&param.ty).ok_or_else(|| {
                            CompileError::Tier2Required {
                                feature: format!("constant buffer '{}'", param.name),
                                reason: "unsupported constant buffer element type (e.g. half/bool/struct) requires Tier-2 Metal".into(),
                            }
                        })?;
                        let var_id = declare_storage_array(&mut b, &param.name, elem_ty, *binding);
                        vars.insert(
                            param.name.clone(),
                            VarBinding::StorageArray { var_id, elem_ty },
                        );
                    } else {
                        let val_ty = SpirvTy::from_msl_interface(&param.ty).ok_or_else(|| {
                            CompileError::Tier2Required {
                                feature: format!("constant value '{}'", param.name),
                                reason: "unsupported constant value type (e.g. half/bool) requires Tier-2 Metal".into(),
                            }
                        })?;
                        let tid = b.ty_id(val_ty);
                        let struct_id = b.alloc_id();
                        push_inst(&mut b.types_globals, OP_TYPE_STRUCT, &[struct_id, tid]);
                        push_inst(&mut b.decorations, OP_DECORATE, &[struct_id, DEC_BLOCK]);
                        push_inst(&mut b.decorations, OP_MEMBER_DECORATE, &[struct_id, 0, DEC_OFFSET, 0]);
                        let ptr = b.ptr_ty(SC_UNIFORM, struct_id);
                        let var_id = b.alloc_id();
                        push_inst(&mut b.types_globals, OP_VARIABLE, &[ptr, var_id, SC_UNIFORM]);
                        push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_DESCRIPTOR_SET, 0]);
                        push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_BINDING, *binding]);
                        b.add_name(var_id, &param.name);
                        vars.insert(param.name.clone(), VarBinding::UniformValue { var_id, val_ty });
                    }
                } else {
                    let elem_ty = SpirvTy::from_msl_interface(&param.ty).ok_or_else(|| {
                        CompileError::Tier2Required {
                            feature: format!("device buffer '{}'", param.name),
                            reason: "device half/bool/struct buffers require Tier-2 Metal".into(),
                        }
                    })?;
                    let var_id = declare_storage_array(&mut b, &param.name, elem_ty, *binding);
                    vars.insert(
                        param.name.clone(),
                        VarBinding::StorageArray { var_id, elem_ty },
                    );
                }
            }
            Some(Attr::Texture(binding)) => {
                let write = matches!(param.ty, MslType::Texture2D { write: true, .. });
                let img_ty = if write {
                    b.storage_image_2d_ty()
                } else {
                    b.sampled_image_2d_ty()
                };
                let ptr = b.ptr_ty(SC_UNIFORM_CONSTANT, img_ty);
                let var_id = b.alloc_id();
                push_inst(
                    &mut b.types_globals,
                    OP_VARIABLE,
                    &[ptr, var_id, SC_UNIFORM_CONSTANT],
                );
                push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_DESCRIPTOR_SET, 0]);
                push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_BINDING, 16 + *binding]);
                b.add_name(var_id, &param.name);
                vars.insert(param.name.clone(), VarBinding::Texture2D { var_id, write });
            }
            Some(Attr::Sampler(binding)) => {
                let sty = b.sampler_ty();
                let ptr = b.ptr_ty(SC_UNIFORM_CONSTANT, sty);
                let var_id = b.alloc_id();
                push_inst(
                    &mut b.types_globals,
                    OP_VARIABLE,
                    &[ptr, var_id, SC_UNIFORM_CONSTANT],
                );
                push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_DESCRIPTOR_SET, 0]);
                push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_BINDING, 32 + *binding]);
                b.add_name(var_id, &param.name);
                vars.insert(param.name.clone(), VarBinding::Sampler { var_id });
            }
            Some(Attr::StageIn) => {
                if let MslType::Struct(sname) = &param.ty {
                    let sdef = module.structs.get(sname).ok_or_else(|| {
                        CompileError::Tier2Required {
                            feature: format!("stage_in struct '{sname}'"),
                            reason: format!("unknown stage_in struct '{sname}'"),
                        }
                    })?;
                    let mut fields = HashMap::new();
                    for field in &sdef.fields {
                        let val_ty = SpirvTy::from_msl_interface(&field.ty).ok_or_else(|| {
                            CompileError::Tier2Required {
                                feature: format!("stage_in field '{}.{}'", sname, field.name),
                                reason: "unsupported stage_in field type (e.g. half/bool) requires Tier-2 Metal".into(),
                            }
                        })?;
                        let tid = b.ty_id(val_ty);
                        let ptr = b.ptr_ty(SC_INPUT, tid);
                        let var_id = b.alloc_id();
                        push_inst(&mut b.types_globals, OP_VARIABLE, &[ptr, var_id, SC_INPUT]);
                        if field.attr == Some(Attr::Position) && entry.stage == ShaderStage::Fragment {
                            // Vulkan / SPIR-V spec: Fragment input position MUST be BuiltIn FragCoord (15),
                            // NEVER BuiltIn Position (0) which is Vertex Output only.
                            push_inst(
                                &mut b.decorations,
                                OP_DECORATE,
                                &[var_id, DEC_BUILTIN, BUILTIN_FRAG_COORD],
                            );
                        } else {
                            let loc = match field.attr {
                                Some(Attr::Attribute(n)) => n,
                                _ => {
                                    let l = next_input_loc;
                                    next_input_loc += 1;
                                    l
                                }
                            };
                            push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_LOCATION, loc]);
                        }
                        b.add_name(var_id, &field.name);
                        interface_ids.push(var_id);
                        fields.insert(field.name.clone(), (var_id, val_ty));
                    }
                    vars.insert(param.name.clone(), VarBinding::StageInStruct { fields });
                } else {
                    return Err(CompileError::Tier2Required {
                        feature: "non-struct [[stage_in]]".into(),
                        reason: "non-struct stage_in parameter requires Tier-2 Metal".into(),
                    });
                }
            }
            Some(Attr::VertexId) => {
                let id = declare_builtin_input(&mut b, &param.name, SpirvTy::UInt, BUILTIN_VERTEX_INDEX);
                interface_ids.push(id);
                vars.insert(
                    param.name.clone(),
                    VarBinding::Input { var_id: id, val_ty: SpirvTy::UInt, extract_components: None },
                );
            }
            Some(Attr::InstanceId) => {
                let id = declare_builtin_input(&mut b, &param.name, SpirvTy::UInt, BUILTIN_INSTANCE_INDEX);
                interface_ids.push(id);
                vars.insert(
                    param.name.clone(),
                    VarBinding::Input { var_id: id, val_ty: SpirvTy::UInt, extract_components: None },
                );
            }
            Some(Attr::ThreadPositionInGrid) => {
                let id = declare_builtin_input(&mut b, &param.name, SpirvTy::Vec3U, BUILTIN_GLOBAL_INVOCATION_ID);
                interface_ids.push(id);
                let extract_components = match param.ty {
                    MslType::Scalar(ScalarKind::UInt) => Some(1),
                    MslType::Vector(ScalarKind::UInt, 2) => Some(2),
                    _ => None,
                };
                vars.insert(
                    param.name.clone(),
                    VarBinding::Input { var_id: id, val_ty: SpirvTy::Vec3U, extract_components },
                );
            }
            Some(Attr::ThreadPositionInThreadgroup) => {
                let id = declare_builtin_input(&mut b, &param.name, SpirvTy::Vec3U, BUILTIN_LOCAL_INVOCATION_ID);
                interface_ids.push(id);
                let extract_components = match param.ty {
                    MslType::Scalar(ScalarKind::UInt) => Some(1),
                    MslType::Vector(ScalarKind::UInt, 2) => Some(2),
                    _ => None,
                };
                vars.insert(
                    param.name.clone(),
                    VarBinding::Input { var_id: id, val_ty: SpirvTy::Vec3U, extract_components },
                );
            }
            Some(Attr::ThreadgroupPositionInGrid) => {
                let id = declare_builtin_input(&mut b, &param.name, SpirvTy::Vec3U, BUILTIN_WORKGROUP_ID);
                interface_ids.push(id);
                let extract_components = match param.ty {
                    MslType::Scalar(ScalarKind::UInt) => Some(1),
                    MslType::Vector(ScalarKind::UInt, 2) => Some(2),
                    _ => None,
                };
                vars.insert(
                    param.name.clone(),
                    VarBinding::Input { var_id: id, val_ty: SpirvTy::Vec3U, extract_components },
                );
            }
            Some(Attr::ThreadsPerThreadgroup) => {
                return Err(CompileError::Tier2Required {
                    feature: "[[threads_per_threadgroup]]".into(),
                    reason: "dynamic threads_per_threadgroup builtin requires Tier-2 Metal".into(),
                });
            }
            other => {
                return Err(CompileError::Tier2Required {
                    feature: format!("parameter '{}' attr {:?}", param.name, other),
                    reason: "unsupported parameter binding requires Tier-2 Metal".into(),
                });
            }
        }
    }

    // 2. Declare output variables for vertex / fragment return types.
    match &entry.return_type {
        MslType::Void => {}
        MslType::Struct(sname) => {
            let sdef = module.structs.get(sname).ok_or_else(|| {
                CompileError::Tier2Required {
                    feature: format!("return struct '{sname}'"),
                    reason: format!("unknown return struct '{sname}'"),
                }
            })?;
            let mut loc = 0u32;
            for field in &sdef.fields {
                let val_ty = SpirvTy::from_msl_interface(&field.ty).ok_or_else(|| {
                    CompileError::Tier2Required {
                        feature: format!("return field '{}.{}'", sname, field.name),
                        reason: "unsupported return struct field type (e.g. half/bool) requires Tier-2 Metal".into(),
                    }
                })?;
                let tid = b.ty_id(val_ty);
                let ptr = b.ptr_ty(SC_OUTPUT, tid);
                let var_id = b.alloc_id();
                push_inst(&mut b.types_globals, OP_VARIABLE, &[ptr, var_id, SC_OUTPUT]);
                if field.attr == Some(Attr::Position) {
                    if entry.stage != ShaderStage::Vertex {
                        return Err(CompileError::Tier2Required {
                            feature: "non-vertex [[position]] output".into(),
                            reason: "[[position]] output is only valid in vertex shaders".into(),
                        });
                    }
                    push_inst(
                        &mut b.decorations,
                        OP_DECORATE,
                        &[var_id, DEC_BUILTIN, BUILTIN_POSITION],
                    );
                } else {
                    push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_LOCATION, loc]);
                    loc += 1;
                }
                b.add_name(var_id, &format!("out_{}", field.name));
                interface_ids.push(var_id);
                out_vars.push((field.name.clone(), var_id, val_ty));
            }
        }
        other => {
            let val_ty = SpirvTy::from_msl_interface(other).ok_or_else(|| {
                CompileError::Tier2Required {
                    feature: format!("return type {other:?}"),
                    reason: "unsupported entry-point return type (e.g. half/bool) requires Tier-2 Metal".into(),
                }
            })?;
            let tid = b.ty_id(val_ty);
            let ptr = b.ptr_ty(SC_OUTPUT, tid);
            let var_id = b.alloc_id();
            push_inst(&mut b.types_globals, OP_VARIABLE, &[ptr, var_id, SC_OUTPUT]);
            if entry.stage == ShaderStage::Vertex {
                push_inst(
                    &mut b.decorations,
                    OP_DECORATE,
                    &[var_id, DEC_BUILTIN, BUILTIN_POSITION],
                );
            } else {
                push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_LOCATION, 0]);
            }
            b.add_name(var_id, "out_color");
            interface_ids.push(var_id);
            return_out_var = Some((var_id, val_ty));
        }
    }

    // 3. Emit function entry point & execution mode.
    let fn_id = b.alloc_id();
    b.add_name(fn_id, &entry.name);
    let exec_model = match entry.stage {
        ShaderStage::Vertex => EXEC_MODEL_VERTEX,
        ShaderStage::Fragment => EXEC_MODEL_FRAGMENT,
        ShaderStage::Compute => EXEC_MODEL_GLCOMPUTE,
    };
    let mut ep_args = vec![exec_model, fn_id];
    encode_string(&mut ep_args, &entry.name);
    ep_args.extend_from_slice(&interface_ids);
    push_inst(&mut b.entry_points, OP_ENTRY_POINT, &ep_args);

    match entry.stage {
        ShaderStage::Fragment => {
            push_inst(
                &mut b.exec_modes,
                OP_EXECUTION_MODE,
                &[fn_id, EXEC_MODE_ORIGIN_UPPER_LEFT],
            );
        }
        ShaderStage::Compute => {
            push_inst(
                &mut b.exec_modes,
                OP_EXECUTION_MODE,
                &[fn_id, EXEC_MODE_LOCAL_SIZE, 64, 1, 1],
            );
        }
        ShaderStage::Vertex => {}
    }

    // 4. Lower function body.
    let mut fn_locals: Vec<u32> = Vec::new();
    let mut fn_body: Vec<u32> = Vec::new();
    let mut terminated = false;

    for stmt in &entry.body {
        if terminated {
            break;
        }
        terminated = emit_stmt(
            &mut b,
            module,
            entry.stage,
            &mut vars,
            &out_vars,
            return_out_var,
            stmt,
            &mut fn_locals,
            &mut fn_body,
        )?;
    }
    if !terminated {
        push_inst(&mut fn_body, OP_RETURN, &[]);
    }

    let entry_label = b.alloc_id();
    push_inst(&mut b.functions, OP_FUNCTION, &[b.void_ty, fn_id, 0, b.fn_void_ty]);
    push_inst(&mut b.functions, OP_LABEL, &[entry_label]);
    b.functions.extend_from_slice(&fn_locals);
    b.functions.extend_from_slice(&fn_body);
    push_inst(&mut b.functions, OP_FUNCTION_END, &[]);

    let bytes = b.finish();
    validate_spirv_bytes(&bytes).map_err(CompileError::EmitError)?;
    Ok(bytes)
}

fn declare_storage_array(b: &mut SpirvBuilder, name: &str, elem_ty: SpirvTy, binding: u32) -> u32 {
    let elem_id = b.ty_id(elem_ty);
    let rarr_id = b.alloc_id();
    push_inst(&mut b.types_globals, OP_TYPE_RUNTIME_ARRAY, &[rarr_id, elem_id]);
    push_inst(
        &mut b.decorations,
        OP_DECORATE,
        &[rarr_id, DEC_ARRAY_STRIDE, elem_ty.array_stride()],
    );
    let struct_id = b.alloc_id();
    push_inst(&mut b.types_globals, OP_TYPE_STRUCT, &[struct_id, rarr_id]);
    push_inst(&mut b.decorations, OP_DECORATE, &[struct_id, DEC_BLOCK]);
    push_inst(&mut b.decorations, OP_MEMBER_DECORATE, &[struct_id, 0, DEC_OFFSET, 0]);
    let ptr = b.ptr_ty(SC_STORAGE_BUFFER, struct_id);
    let var_id = b.alloc_id();
    push_inst(
        &mut b.types_globals,
        OP_VARIABLE,
        &[ptr, var_id, SC_STORAGE_BUFFER],
    );
    push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_DESCRIPTOR_SET, 0]);
    push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_BINDING, binding]);
    b.add_name(var_id, name);
    var_id
}

fn declare_builtin_input(b: &mut SpirvBuilder, name: &str, ty: SpirvTy, builtin: u32) -> u32 {
    let tid = b.ty_id(ty);
    let ptr = b.ptr_ty(SC_INPUT, tid);
    let var_id = b.alloc_id();
    push_inst(&mut b.types_globals, OP_VARIABLE, &[ptr, var_id, SC_INPUT]);
    push_inst(&mut b.decorations, OP_DECORATE, &[var_id, DEC_BUILTIN, builtin]);
    b.add_name(var_id, name);
    var_id
}

#[allow(clippy::too_many_arguments)]
fn emit_stmt(
    b: &mut SpirvBuilder,
    module: &MslModule,
    stage: ShaderStage,
    vars: &mut HashMap<String, VarBinding>,
    out_vars: &[(String, u32, SpirvTy)],
    return_out_var: Option<(u32, SpirvTy)>,
    stmt: &Stmt,
    fn_locals: &mut Vec<u32>,
    body: &mut Vec<u32>,
) -> Result<bool, CompileError> {
    match stmt {
        Stmt::VarDecl { ty, name, init } => {
            if let MslType::Struct(sname) = ty {
                let sdef = module.structs.get(sname).ok_or_else(|| {
                    CompileError::Tier2Required {
                        feature: format!("local struct '{sname}'"),
                        reason: format!("unknown struct '{sname}'"),
                    }
                })?;
                if init.is_some() {
                    return Err(CompileError::Tier2Required {
                        feature: "struct initializer".into(),
                        reason: "struct variable initialization requires Tier-2 Metal".into(),
                    });
                }
                let mut fields = HashMap::new();
                for f in &sdef.fields {
                    let fty = SpirvTy::from_msl(&f.ty).ok_or_else(|| {
                        CompileError::Tier2Required {
                            feature: format!("struct field '{}.{}'", sname, f.name),
                            reason: "unsupported local struct field type requires Tier-2 Metal".into(),
                        }
                    })?;
                    let ftid = b.ty_id(fty);
                    let ptr = b.ptr_ty(SC_FUNCTION, ftid);
                    let vid = b.alloc_id();
                    push_inst(fn_locals, OP_VARIABLE, &[ptr, vid, SC_FUNCTION]);
                    fields.insert(f.name.clone(), (vid, fty));
                }
                vars.insert(name.clone(), VarBinding::LocalStruct { fields });
            } else {
                let sty = SpirvTy::from_msl(ty).ok_or_else(|| {
                    CompileError::Tier2Required {
                        feature: format!("local var type {ty:?}"),
                        reason: "unsupported local variable type requires Tier-2 Metal".into(),
                    }
                })?;
                let tid = b.ty_id(sty);
                let ptr = b.ptr_ty(SC_FUNCTION, tid);
                let vid = b.alloc_id();
                push_inst(fn_locals, OP_VARIABLE, &[ptr, vid, SC_FUNCTION]);
                if let Some(init_expr) = init {
                    let (val_id, val_ty) = emit_expr(b, stage, vars, init_expr, body)?;
                    let coerced = coerce_value(b, val_id, val_ty, sty, body)?;
                    push_inst(body, OP_STORE, &[vid, coerced]);
                }
                vars.insert(name.clone(), VarBinding::Local { var_id: vid, val_ty: sty });
            }
            Ok(false)
        }
        Stmt::Assign { target, value } => {
            let (val_id, val_ty) = emit_expr(b, stage, vars, value, body)?;
            match target {
                Expr::Index { base, index } => {
                    if let Expr::Ident(bname) = base.as_ref() {
                        if let Some(VarBinding::StorageArray { var_id, elem_ty }) = vars.get(bname).cloned() {
                            let (idx_id, idx_ty) = emit_expr(b, stage, vars, index, body)?;
                            let idx_u32 = coerce_value(b, idx_id, idx_ty, SpirvTy::UInt, body)?;
                            let zero = b.const_u32(0);
                            let elem_tid = b.ty_id(elem_ty);
                            let elem_ptr_ty = b.ptr_ty(SC_STORAGE_BUFFER, elem_tid);
                            let ptr_id = b.alloc_id();
                            push_inst(body, OP_ACCESS_CHAIN, &[elem_ptr_ty, ptr_id, var_id, zero, idx_u32]);
                            let coerced = coerce_value(b, val_id, val_ty, elem_ty, body)?;
                            push_inst(body, OP_STORE, &[ptr_id, coerced]);
                            return Ok(false);
                        }
                    }
                    return Err(CompileError::Tier2Required {
                        feature: "indexed assignment".into(),
                        reason: "unsupported indexed assignment target requires Tier-2 Metal".into(),
                    });
                }
                Expr::Member { base, field } => {
                    if let Expr::Ident(sname) = base.as_ref() {
                        if let Some(VarBinding::LocalStruct { fields }) = vars.get(sname).cloned() {
                            if let Some(&(vid, fty)) = fields.get(field) {
                                let coerced = coerce_value(b, val_id, val_ty, fty, body)?;
                                push_inst(body, OP_STORE, &[vid, coerced]);
                                return Ok(false);
                            }
                        }
                    }
                    return Err(CompileError::Tier2Required {
                        feature: format!("member/swizzle assignment '.{field}'"),
                        reason: "vector component or nested member assignment requires Tier-2 Metal".into(),
                    });
                }
                Expr::Ident(vname) => {
                    if let Some(VarBinding::Local { var_id, val_ty: dst_ty }) = vars.get(vname).cloned() {
                        let coerced = coerce_value(b, val_id, val_ty, dst_ty, body)?;
                        push_inst(body, OP_STORE, &[var_id, coerced]);
                        return Ok(false);
                    }
                    return Err(CompileError::Tier2Required {
                        feature: format!("assignment to '{vname}'"),
                        reason: format!("cannot assign to non-local binding '{vname}' in Tier-1"),
                    });
                }
                _ => {
                    return Err(CompileError::Tier2Required {
                        feature: "complex assignment LHS".into(),
                        reason: "unsupported assignment target requires Tier-2 Metal".into(),
                    });
                }
            }
        }
        Stmt::If { cond, then_branch, else_branch } => {
            let (cond_id, cond_ty) = emit_expr(b, stage, vars, cond, body)?;
            let cond_bool = match cond_ty {
                SpirvTy::Bool => cond_id,
                SpirvTy::Float => {
                    let z = b.const_f32(0.0);
                    let bty = b.ty_id(SpirvTy::Bool);
                    let c = b.alloc_id();
                    push_inst(body, OP_F_ORD_NOT_EQUAL, &[bty, c, cond_id, z]);
                    c
                }
                SpirvTy::Int => {
                    let z = b.const_i32(0);
                    let bty = b.ty_id(SpirvTy::Bool);
                    let c = b.alloc_id();
                    push_inst(body, OP_I_NOT_EQUAL, &[bty, c, cond_id, z]);
                    c
                }
                SpirvTy::UInt => {
                    let z = b.const_u32(0);
                    let bty = b.ty_id(SpirvTy::Bool);
                    let c = b.alloc_id();
                    push_inst(body, OP_I_NOT_EQUAL, &[bty, c, cond_id, z]);
                    c
                }
                other => {
                    return Err(CompileError::Tier2Required {
                        feature: format!("if condition of type {other:?}"),
                        reason: "non-scalar if condition requires Tier-2 Metal".into(),
                    });
                }
            };
            let then_label = b.alloc_id();
            let merge_label = b.alloc_id();
            let else_label = if else_branch.is_empty() {
                merge_label
            } else {
                b.alloc_id()
            };
            push_inst(body, OP_SELECTION_MERGE, &[merge_label, 0]);
            push_inst(body, OP_BRANCH_CONDITIONAL, &[cond_bool, then_label, else_label]);

            push_inst(body, OP_LABEL, &[then_label]);
            let mut then_term = false;
            for s in then_branch {
                if then_term { break; }
                then_term = emit_stmt(b, module, stage, vars, out_vars, return_out_var, s, fn_locals, body)?;
            }
            if !then_term {
                push_inst(body, OP_BRANCH, &[merge_label]);
            }

            if !else_branch.is_empty() {
                push_inst(body, OP_LABEL, &[else_label]);
                let mut else_term = false;
                for s in else_branch {
                    if else_term { break; }
                    else_term = emit_stmt(b, module, stage, vars, out_vars, return_out_var, s, fn_locals, body)?;
                }
                if !else_term {
                    push_inst(body, OP_BRANCH, &[merge_label]);
                }
            }
            push_inst(body, OP_LABEL, &[merge_label]);
            Ok(false)
        }
        Stmt::Return(expr) => {
            if let Some(expr) = expr {
                if let Expr::Ident(ret_name) = expr {
                    if let Some(VarBinding::LocalStruct { fields }) = vars.get(ret_name).cloned() {
                        for (fname, out_var_id, out_ty) in out_vars {
                            let &(src_vid, src_ty) = fields.get(fname).ok_or_else(|| {
                                CompileError::Tier2Required {
                                    feature: format!("return struct field '{fname}'"),
                                    reason: "return struct field mismatch".into(),
                                }
                            })?;
                            let src_tid = b.ty_id(src_ty);
                            let loaded = b.alloc_id();
                            push_inst(body, OP_LOAD, &[src_tid, loaded, src_vid]);
                            let coerced = coerce_value(b, loaded, src_ty, *out_ty, body)?;
                            push_inst(body, OP_STORE, &[*out_var_id, coerced]);
                        }
                    } else if let Some((out_id, out_ty)) = return_out_var {
                        let (val_id, val_ty) = emit_expr(b, stage, vars, expr, body)?;
                        let coerced = coerce_value(b, val_id, val_ty, out_ty, body)?;
                        push_inst(body, OP_STORE, &[out_id, coerced]);
                    } else {
                        return Err(CompileError::Tier2Required {
                            feature: "return value".into(),
                            reason: "unexpected return value in struct/void entry point".into(),
                        });
                    }
                } else if let Some((out_id, out_ty)) = return_out_var {
                    let (val_id, val_ty) = emit_expr(b, stage, vars, expr, body)?;
                    let coerced = coerce_value(b, val_id, val_ty, out_ty, body)?;
                    push_inst(body, OP_STORE, &[out_id, coerced]);
                } else {
                    return Err(CompileError::Tier2Required {
                        feature: "struct return expression".into(),
                        reason: "returning non-identifier struct expression requires Tier-2 Metal".into(),
                    });
                }
            }
            push_inst(body, OP_RETURN, &[]);
            Ok(true)
        }
        Stmt::ExprStmt(expr) => {
            if let Expr::MethodCall { receiver, method, args } = expr {
                if method == "write" && args.len() >= 2 {
                    if let Expr::Ident(tname) = receiver.as_ref() {
                        if let Some(VarBinding::Texture2D { var_id, write: true }) = vars.get(tname).cloned() {
                            let (texel_id, texel_ty) = emit_expr(b, stage, vars, &args[0], body)?;
                            let texel = coerce_value(b, texel_id, texel_ty, SpirvTy::Vec4F, body)?;
                            let (coord_id, coord_ty) = emit_expr(b, stage, vars, &args[1], body)?;
                            let coord = coerce_value(b, coord_id, coord_ty, SpirvTy::Vec2U, body)?;
                            let img_ty = b.storage_image_2d_ty();
                            let loaded_img = b.alloc_id();
                            push_inst(body, OP_LOAD, &[img_ty, loaded_img, var_id]);
                            push_inst(body, OP_IMAGE_WRITE, &[loaded_img, coord, texel]);
                            return Ok(false);
                        }
                    }
                }
            }
            let _ = emit_expr(b, stage, vars, expr, body)?;
            Ok(false)
        }
    }
}

fn emit_expr(
    b: &mut SpirvBuilder,
    stage: ShaderStage,
    vars: &HashMap<String, VarBinding>,
    expr: &Expr,
    body: &mut Vec<u32>,
) -> Result<(u32, SpirvTy), CompileError> {
    match expr {
        Expr::FloatLit(v) => Ok((b.const_f32(*v), SpirvTy::Float)),
        Expr::IntLit(v) => {
            if *v < 0 {
                Ok((b.const_i32(*v as i32), SpirvTy::Int))
            } else {
                Ok((b.const_u32(*v as u32), SpirvTy::UInt))
            }
        }
        Expr::BoolLit(v) => Ok((b.const_bool(*v), SpirvTy::Bool)),
        Expr::Ident(name) => match vars.get(name) {
            Some(VarBinding::Input { var_id, val_ty, extract_components }) => {
                let tid = b.ty_id(*val_ty);
                let loaded = b.alloc_id();
                push_inst(body, OP_LOAD, &[tid, loaded, *var_id]);
                match (*extract_components, *val_ty) {
                    (Some(1), SpirvTy::Vec3U) => {
                        let utid = b.ty_id(SpirvTy::UInt);
                        let comp = b.alloc_id();
                        push_inst(body, OP_COMPOSITE_EXTRACT, &[utid, comp, loaded, 0]);
                        Ok((comp, SpirvTy::UInt))
                    }
                    (Some(2), SpirvTy::Vec3U) => {
                        let v2tid = b.ty_id(SpirvTy::Vec2U);
                        let comp = b.alloc_id();
                        push_inst(body, OP_VECTOR_SHUFFLE, &[v2tid, comp, loaded, loaded, 0, 1]);
                        Ok((comp, SpirvTy::Vec2U))
                    }
                    _ => Ok((loaded, *val_ty)),
                }
            }
            Some(VarBinding::Local { var_id, val_ty }) => {
                let tid = b.ty_id(*val_ty);
                let loaded = b.alloc_id();
                push_inst(body, OP_LOAD, &[tid, loaded, *var_id]);
                Ok((loaded, *val_ty))
            }
            Some(VarBinding::UniformValue { var_id, val_ty }) => {
                let zero = b.const_i32(0);
                let tid = b.ty_id(*val_ty);
                let pty = b.ptr_ty(SC_UNIFORM, tid);
                let ptr = b.alloc_id();
                push_inst(body, OP_ACCESS_CHAIN, &[pty, ptr, *var_id, zero]);
                let loaded = b.alloc_id();
                push_inst(body, OP_LOAD, &[tid, loaded, ptr]);
                Ok((loaded, *val_ty))
            }
            Some(VarBinding::StorageArray { var_id, elem_ty }) => {
                let zero = b.const_u32(0);
                let tid = b.ty_id(*elem_ty);
                let pty = b.ptr_ty(SC_STORAGE_BUFFER, tid);
                let ptr = b.alloc_id();
                push_inst(body, OP_ACCESS_CHAIN, &[pty, ptr, *var_id, zero, zero]);
                let loaded = b.alloc_id();
                push_inst(body, OP_LOAD, &[tid, loaded, ptr]);
                Ok((loaded, *elem_ty))
            }
            _ => Err(CompileError::Tier2Required {
                feature: format!("identifier '{name}'"),
                reason: format!("unbound identifier or global constant '{name}' requires Tier-2 Metal"),
            }),
        },
        Expr::Index { base, index } => {
            if let Expr::Ident(bname) = base.as_ref() {
                if let Some(VarBinding::StorageArray { var_id, elem_ty }) = vars.get(bname) {
                    let (idx_id, idx_ty) = emit_expr(b, stage, vars, index, body)?;
                    let idx_u32 = coerce_value(b, idx_id, idx_ty, SpirvTy::UInt, body)?;
                    let zero = b.const_u32(0);
                    let tid = b.ty_id(*elem_ty);
                    let pty = b.ptr_ty(SC_STORAGE_BUFFER, tid);
                    let ptr = b.alloc_id();
                    push_inst(body, OP_ACCESS_CHAIN, &[pty, ptr, *var_id, zero, idx_u32]);
                    let loaded = b.alloc_id();
                    push_inst(body, OP_LOAD, &[tid, loaded, ptr]);
                    return Ok((loaded, *elem_ty));
                }
            }
            Err(CompileError::Tier2Required {
                feature: "index expression".into(),
                reason: "indexing non-buffer expression requires Tier-2 Metal".into(),
            })
        }
        Expr::Member { base, field } => {
            if let Expr::Ident(sname) = base.as_ref() {
                match vars.get(sname) {
                    Some(VarBinding::UniformStruct { var_id, fields }) => {
                        if let Some((idx, (_, fty))) = fields.iter().enumerate().find(|(_, (n, _))| n == field) {
                            let idx_c = b.const_i32(idx as i32);
                            let tid = b.ty_id(*fty);
                            let pty = b.ptr_ty(SC_UNIFORM, tid);
                            let ptr = b.alloc_id();
                            push_inst(body, OP_ACCESS_CHAIN, &[pty, ptr, *var_id, idx_c]);
                            let loaded = b.alloc_id();
                            push_inst(body, OP_LOAD, &[tid, loaded, ptr]);
                            return Ok((loaded, *fty));
                        }
                        return Err(CompileError::Tier2Required {
                            feature: format!("{sname}.{field}"),
                            reason: format!("unknown struct field '{field}'"),
                        });
                    }
                    Some(VarBinding::StageInStruct { fields }) => {
                        if let Some(&(vid, fty)) = fields.get(field) {
                            let tid = b.ty_id(fty);
                            let loaded = b.alloc_id();
                            push_inst(body, OP_LOAD, &[tid, loaded, vid]);
                            return Ok((loaded, fty));
                        }
                        return Err(CompileError::Tier2Required {
                            feature: format!("{sname}.{field}"),
                            reason: format!("unknown stage_in field '{field}'"),
                        });
                    }
                    Some(VarBinding::LocalStruct { fields }) => {
                        if let Some(&(vid, fty)) = fields.get(field) {
                            let tid = b.ty_id(fty);
                            let loaded = b.alloc_id();
                            push_inst(body, OP_LOAD, &[tid, loaded, vid]);
                            return Ok((loaded, fty));
                        }
                        return Err(CompileError::Tier2Required {
                            feature: format!("{sname}.{field}"),
                            reason: format!("unknown local struct field '{field}'"),
                        });
                    }
                    _ => {}
                }
            }
            let (base_id, base_ty) = emit_expr(b, stage, vars, base, body)?;
            emit_swizzle(b, base_id, base_ty, field, body)
        }
        Expr::MethodCall { receiver, method, args } => {
            if method == "sample" && args.len() >= 2 {
                if let (Expr::Ident(tname), Expr::Ident(sname)) = (receiver.as_ref(), &args[0]) {
                    if let (
                        Some(VarBinding::Texture2D { var_id: img_var, write: false }),
                        Some(VarBinding::Sampler { var_id: smp_var }),
                    ) = (vars.get(tname), vars.get(sname))
                    {
                        let img_ty = b.sampled_image_2d_ty();
                        let smp_ty = b.sampler_ty();
                        let comb_ty = b.combined_image_sampler_ty();
                        let loaded_img = b.alloc_id();
                        let loaded_smp = b.alloc_id();
                        let combined = b.alloc_id();
                        push_inst(body, OP_LOAD, &[img_ty, loaded_img, *img_var]);
                        push_inst(body, OP_LOAD, &[smp_ty, loaded_smp, *smp_var]);
                        push_inst(body, OP_SAMPLED_IMAGE, &[comb_ty, combined, loaded_img, loaded_smp]);
                        let (uv_id, uv_ty) = emit_expr(b, stage, vars, &args[1], body)?;
                        let uv = coerce_value(b, uv_id, uv_ty, SpirvTy::Vec2F, body)?;
                        let v4_ty = b.ty_id(SpirvTy::Vec4F);
                        let sampled = b.alloc_id();
                        // Implicit LOD is ONLY valid in Fragment shaders per Vulkan/SPIR-V spec.
                        // Use OpImageSampleExplicitLod with Lod in Vertex/Compute or when `level(...)` is given.
                        if stage == ShaderStage::Fragment && args.len() == 2 {
                            push_inst(body, OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[v4_ty, sampled, combined, uv]);
                        } else {
                            let lod_id = if let Some(Expr::Call { callee, args: largs }) = args.get(2) {
                                if callee == "level" && largs.len() == 1 {
                                    let (lid, lty) = emit_expr(b, stage, vars, &largs[0], body)?;
                                    coerce_value(b, lid, lty, SpirvTy::Float, body)?
                                } else {
                                    return Err(CompileError::Tier2Required {
                                        feature: format!("sample modifier '{callee}'"),
                                        reason: "unsupported texture.sample modifier requires Tier-2 Metal".into(),
                                    });
                                }
                            } else if args.len() > 2 {
                                return Err(CompileError::Tier2Required {
                                    feature: "texture.sample extra args".into(),
                                    reason: "unsupported texture.sample arguments require Tier-2 Metal".into(),
                                });
                            } else {
                                b.const_f32(0.0)
                            };
                            push_inst(
                                body,
                                OP_IMAGE_SAMPLE_EXPLICIT_LOD,
                                &[v4_ty, sampled, combined, uv, IMAGE_OPERAND_LOD, lod_id],
                            );
                        }
                        return Ok((sampled, SpirvTy::Vec4F));
                    }
                }
            }
            Err(CompileError::Tier2Required {
                feature: format!("method '.{method}()'"),
                reason: format!("unsupported method call '.{method}()' requires Tier-2 Metal"),
            })
        }
        Expr::Call { callee, args } => {
            if let Some(target_ty) = crate::msl::parse_builtin_type(callee).and_then(|t| SpirvTy::from_msl(&t)) {
                return emit_ctor(b, stage, vars, target_ty, args, body);
            }
            Err(CompileError::Tier2Required {
                feature: format!("call '{callee}()'"),
                reason: format!("builtin/helper call '{callee}()' requires Tier-2 Metal"),
            })
        }
        Expr::Unary { op, rhs } => {
            if *op == '-' {
                if let Expr::IntLit(v) = rhs.as_ref() {
                    return Ok((b.const_i32(v.wrapping_neg() as i32), SpirvTy::Int));
                }
            }
            let (rid, rty) = emit_expr(b, stage, vars, rhs, body)?;
            match (*op, rty) {
                ('-', ty) if ty.is_float_like() => {
                    let tid = b.ty_id(ty);
                    let res = b.alloc_id();
                    push_inst(body, OP_F_NEGATE, &[tid, res, rid]);
                    Ok((res, ty))
                }
                ('-', ty) if ty.is_signed_int_like() => {
                    let tid = b.ty_id(ty);
                    let res = b.alloc_id();
                    push_inst(body, OP_S_NEGATE, &[tid, res, rid]);
                    Ok((res, ty))
                }
                ('!', SpirvTy::Bool) => {
                    let tid = b.ty_id(SpirvTy::Bool);
                    let res = b.alloc_id();
                    push_inst(body, OP_LOGICAL_NOT, &[tid, res, rid]);
                    Ok((res, SpirvTy::Bool))
                }
                _ => Err(CompileError::Tier2Required {
                    feature: format!("unary '{op}' on {rty:?}"),
                    reason: "unsupported unary operator/type combination requires Tier-2 Metal".into(),
                }),
            }
        }
        Expr::Binary { op, lhs, rhs } => {
            let (lid, lty) = emit_expr(b, stage, vars, lhs, body)?;
            let (rid, rty) = emit_expr(b, stage, vars, rhs, body)?;
            let common_ty = promote_type(lty, rty)?;
            let lval = coerce_value(b, lid, lty, common_ty, body)?;
            let rval = coerce_value(b, rid, rty, common_ty, body)?;
            match op {
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
                    let opcode = if common_ty.is_float_like() {
                        match op {
                            BinOp::Add => OP_F_ADD,
                            BinOp::Sub => OP_F_SUB,
                            BinOp::Mul => OP_F_MUL,
                            BinOp::Div => OP_F_DIV,
                            _ => unreachable!(),
                        }
                    } else if common_ty.is_signed_int_like() {
                        match op {
                            BinOp::Add => OP_I_ADD,
                            BinOp::Sub => OP_I_SUB,
                            BinOp::Mul => OP_I_MUL,
                            BinOp::Div => OP_S_DIV,
                            _ => unreachable!(),
                        }
                    } else if common_ty.is_unsigned_int_like() {
                        match op {
                            BinOp::Add => OP_I_ADD,
                            BinOp::Sub => OP_I_SUB,
                            BinOp::Mul => OP_I_MUL,
                            BinOp::Div => OP_U_DIV,
                            _ => unreachable!(),
                        }
                    } else {
                        return Err(CompileError::Tier2Required {
                            feature: format!("arithmetic on {common_ty:?}"),
                            reason: "arithmetic on non-numeric type requires Tier-2 Metal".into(),
                        });
                    };
                    let tid = b.ty_id(common_ty);
                    let res = b.alloc_id();
                    push_inst(body, opcode, &[tid, res, lval, rval]);
                    Ok((res, common_ty))
                }
                BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Eq | BinOp::Ne => {
                    if common_ty.components() != 1 {
                        return Err(CompileError::Tier2Required {
                            feature: format!("vector comparison on {common_ty:?}"),
                            reason: "vector relational comparison requires Tier-2 Metal".into(),
                        });
                    }
                    let bty = b.ty_id(SpirvTy::Bool);
                    let res = b.alloc_id();
                    let opcode = if common_ty.is_float_like() {
                        match op {
                            BinOp::Lt => OP_F_ORD_LESS_THAN,
                            BinOp::Le => OP_F_ORD_LESS_THAN_EQUAL,
                            BinOp::Gt => OP_F_ORD_GREATER_THAN,
                            BinOp::Ge => OP_F_ORD_GREATER_THAN_EQUAL,
                            BinOp::Eq => OP_F_ORD_EQUAL,
                            BinOp::Ne => OP_F_ORD_NOT_EQUAL,
                            _ => unreachable!(),
                        }
                    } else if common_ty.is_signed_int_like() {
                        match op {
                            BinOp::Lt => OP_S_LESS_THAN,
                            BinOp::Le => OP_S_LESS_THAN_EQUAL,
                            BinOp::Gt => OP_S_GREATER_THAN,
                            BinOp::Ge => OP_S_GREATER_THAN_EQUAL,
                            BinOp::Eq => OP_I_EQUAL,
                            BinOp::Ne => OP_I_NOT_EQUAL,
                            _ => unreachable!(),
                        }
                    } else if common_ty.is_unsigned_int_like() {
                        match op {
                            BinOp::Lt => OP_U_LESS_THAN,
                            BinOp::Le => OP_U_LESS_THAN_EQUAL,
                            BinOp::Gt => OP_U_GREATER_THAN,
                            BinOp::Ge => OP_U_GREATER_THAN_EQUAL,
                            BinOp::Eq => OP_I_EQUAL,
                            BinOp::Ne => OP_I_NOT_EQUAL,
                            _ => unreachable!(),
                        }
                    } else {
                        return Err(CompileError::Tier2Required {
                            feature: format!("comparison on {common_ty:?}"),
                            reason: "unsupported comparison operand type requires Tier-2 Metal".into(),
                        });
                    };
                    push_inst(body, opcode, &[bty, res, lval, rval]);
                    Ok((res, SpirvTy::Bool))
                }
                BinOp::BitAnd | BinOp::BitOr => {
                    if !common_ty.is_int_like() {
                        return Err(CompileError::Tier2Required {
                            feature: format!("bitwise op on {common_ty:?}"),
                            reason: "bitwise & / | require integer operands in SPIR-V".into(),
                        });
                    }
                    let tid = b.ty_id(common_ty);
                    let res = b.alloc_id();
                    let opcode = if matches!(op, BinOp::BitAnd) {
                        OP_BITWISE_AND
                    } else {
                        OP_BITWISE_OR
                    };
                    push_inst(body, opcode, &[tid, res, lval, rval]);
                    Ok((res, common_ty))
                }
            }
        }
    }
}

fn emit_swizzle(
    b: &mut SpirvBuilder,
    base_id: u32,
    base_ty: SpirvTy,
    swizzle: &str,
    body: &mut Vec<u32>,
) -> Result<(u32, SpirvTy), CompileError> {
    if base_ty.components() == 1 || swizzle.is_empty() || swizzle.len() > 4 {
        return Err(CompileError::Tier2Required {
            feature: format!("swizzle '.{swizzle}' on {base_ty:?}"),
            reason: "invalid or unsupported vector swizzle requires Tier-2 Metal".into(),
        });
    }
    let mut lanes = Vec::with_capacity(swizzle.len());
    for c in swizzle.chars() {
        let lane = match c {
            'x' | 'r' => 0u32,
            'y' | 'g' => 1u32,
            'z' | 'b' => 2u32,
            'w' | 'a' => 3u32,
            _ => {
                return Err(CompileError::Tier2Required {
                    feature: format!("member '.{swizzle}'"),
                    reason: format!("unknown member/swizzle '.{swizzle}' on {base_ty:?}"),
                });
            }
        };
        if lane >= base_ty.components() as u32 {
            return Err(CompileError::Tier2Required {
                feature: format!("swizzle '.{swizzle}'"),
                reason: format!(
                    "swizzle lane {lane} out of bounds for {}-component vector {base_ty:?}",
                    base_ty.components()
                ),
            });
        }
        lanes.push(lane);
    }
    let elem = base_ty.scalar_elem();
    if lanes.len() == 1 {
        let tid = b.ty_id(elem);
        let res = b.alloc_id();
        push_inst(body, OP_COMPOSITE_EXTRACT, &[tid, res, base_id, lanes[0]]);
        return Ok((res, elem));
    }
    let out_ty = SpirvTy::with_components(elem, lanes.len() as u8).ok_or_else(|| {
        CompileError::Tier2Required {
            feature: format!("swizzle result '.{swizzle}'"),
            reason: "unsupported swizzle result vector type".into(),
        }
    })?;
    let tid = b.ty_id(out_ty);
    let res = b.alloc_id();
    let mut ops = vec![tid, res, base_id, base_id];
    ops.extend_from_slice(&lanes);
    push_inst(body, OP_VECTOR_SHUFFLE, &ops);
    Ok((res, out_ty))
}

fn emit_ctor(
    b: &mut SpirvBuilder,
    stage: ShaderStage,
    vars: &HashMap<String, VarBinding>,
    target_ty: SpirvTy,
    args: &[Expr],
    body: &mut Vec<u32>,
) -> Result<(u32, SpirvTy), CompileError> {
    if args.is_empty() {
        return Ok((b.zero_const(target_ty), target_ty));
    }
    if target_ty.components() == 1 {
        if args.len() != 1 {
            return Err(CompileError::Tier2Required {
                feature: "scalar constructor".into(),
                reason: "multi-arg scalar constructor requires Tier-2 Metal".into(),
            });
        }
        let (v, ty) = emit_expr(b, stage, vars, &args[0], body)?;
        let c = coerce_value(b, v, ty, target_ty, body)?;
        return Ok((c, target_ty));
    }
    let dst_elem = target_ty.scalar_elem();
    if args.len() == 1 {
        let (v, ty) = emit_expr(b, stage, vars, &args[0], body)?;
        if ty == target_ty {
            return Ok((v, target_ty));
        }
        if ty.components() == 1 {
            let s = coerce_value(b, v, ty, dst_elem, body)?;
            let tid = b.ty_id(target_ty);
            let res = b.alloc_id();
            let mut ops = vec![tid, res];
            for _ in 0..target_ty.components() {
                ops.push(s);
            }
            push_inst(body, OP_COMPOSITE_CONSTRUCT, &ops);
            return Ok((res, target_ty));
        }
        if ty.components() == target_ty.components() {
            // Component-wise vector type conversion (e.g. `float2(uint2_val)`):
            // extract each lane using the SOURCE element type, then convert to `dst_elem`.
            let src_elem = ty.scalar_elem();
            let src_etid = b.ty_id(src_elem);
            let mut converted = Vec::with_capacity(ty.components() as usize);
            for lane in 0..ty.components() {
                let extracted = b.alloc_id();
                push_inst(body, OP_COMPOSITE_EXTRACT, &[src_etid, extracted, v, lane as u32]);
                converted.push(coerce_value(b, extracted, src_elem, dst_elem, body)?);
            }
            let tid = b.ty_id(target_ty);
            let res = b.alloc_id();
            let mut ops = vec![tid, res];
            ops.extend_from_slice(&converted);
            push_inst(body, OP_COMPOSITE_CONSTRUCT, &ops);
            return Ok((res, target_ty));
        }
        return Err(CompileError::Tier2Required {
            feature: "vector constructor conversion".into(),
            reason: format!("cannot convert {ty:?} to {target_ty:?} in Tier-1"),
        });
    }

    let mut scalar_ids = Vec::new();
    for arg in args {
        let (vid, vty) = emit_expr(b, stage, vars, arg, body)?;
        if vty.components() == 1 {
            scalar_ids.push(coerce_value(b, vid, vty, dst_elem, body)?);
        } else {
            // Extract with the SOURCE vector's component type, then convert to `dst_elem`.
            let src_elem = vty.scalar_elem();
            let src_etid = b.ty_id(src_elem);
            for lane in 0..vty.components() {
                let extracted = b.alloc_id();
                push_inst(body, OP_COMPOSITE_EXTRACT, &[src_etid, extracted, vid, lane as u32]);
                scalar_ids.push(coerce_value(b, extracted, src_elem, dst_elem, body)?);
            }
        }
    }
    let need = target_ty.components() as usize;
    if scalar_ids.len() != need {
        return Err(CompileError::Tier2Required {
            feature: "vector constructor arity".into(),
            reason: format!(
                "vector constructor {target_ty:?} expected {need} components, got {}",
                scalar_ids.len()
            ),
        });
    }
    let tid = b.ty_id(target_ty);
    let res = b.alloc_id();
    let mut ops = vec![tid, res];
    ops.extend_from_slice(&scalar_ids);
    push_inst(body, OP_COMPOSITE_CONSTRUCT, &ops);
    Ok((res, target_ty))
}

fn promote_type(a: SpirvTy, b: SpirvTy) -> Result<SpirvTy, CompileError> {
    if a == b {
        return Ok(a);
    }
    if a == SpirvTy::Bool || b == SpirvTy::Bool {
        return Err(CompileError::Tier2Required {
            feature: "bool mixed promotion".into(),
            reason: format!("cannot promote {a:?} and {b:?}"),
        });
    }
    let elem = if a.is_float_like() || b.is_float_like() {
        SpirvTy::Float
    } else if a.is_signed_int_like() && b.is_signed_int_like() {
        SpirvTy::Int
    } else if a.is_signed_int_like() || b.is_signed_int_like() {
        // Mixing Int with positive UInt literal (e.g. `int x < 10`) keeps signed Int.
        SpirvTy::Int
    } else {
        SpirvTy::UInt
    };
    let comps = a.components().max(b.components());
    if a.components() != 1 && b.components() != 1 && a.components() != b.components() {
        return Err(CompileError::Tier2Required {
            feature: "mismatched vector width".into(),
            reason: format!("cannot promote {a:?} and {b:?}"),
        });
    }
    SpirvTy::with_components(elem, comps).ok_or_else(|| CompileError::Tier2Required {
        feature: "type promotion".into(),
        reason: format!("cannot promote {a:?} and {b:?}"),
    })
}

fn coerce_value(
    b: &mut SpirvBuilder,
    val_id: u32,
    from: SpirvTy,
    to: SpirvTy,
    body: &mut Vec<u32>,
) -> Result<u32, CompileError> {
    if from == to {
        return Ok(val_id);
    }
    match (from, to) {
        (SpirvTy::UInt, SpirvTy::Float) => {
            let tid = b.ty_id(SpirvTy::Float);
            let res = b.alloc_id();
            push_inst(body, OP_CONVERT_U_TO_F, &[tid, res, val_id]);
            Ok(res)
        }
        (SpirvTy::Int, SpirvTy::Float) => {
            let tid = b.ty_id(SpirvTy::Float);
            let res = b.alloc_id();
            push_inst(body, OP_CONVERT_S_TO_F, &[tid, res, val_id]);
            Ok(res)
        }
        (SpirvTy::Float, SpirvTy::Int) => {
            let tid = b.ty_id(SpirvTy::Int);
            let res = b.alloc_id();
            push_inst(body, OP_CONVERT_F_TO_S, &[tid, res, val_id]);
            Ok(res)
        }
        (SpirvTy::Float, SpirvTy::UInt) => {
            let tid = b.ty_id(SpirvTy::UInt);
            let res = b.alloc_id();
            push_inst(body, OP_CONVERT_F_TO_U, &[tid, res, val_id]);
            Ok(res)
        }
        (SpirvTy::Int, SpirvTy::UInt) | (SpirvTy::UInt, SpirvTy::Int) => {
            let tid = b.ty_id(to);
            let res = b.alloc_id();
            push_inst(body, OP_BITCAST, &[tid, res, val_id]);
            Ok(res)
        }
        (s, v) if s.components() == 1 && v.components() > 1 => {
            let elem_id = coerce_value(b, val_id, s, v.scalar_elem(), body)?;
            let tid = b.ty_id(v);
            let res = b.alloc_id();
            let mut ops = vec![tid, res];
            for _ in 0..v.components() {
                ops.push(elem_id);
            }
            push_inst(body, OP_COMPOSITE_CONSTRUCT, &ops);
            Ok(res)
        }
        (SpirvTy::Vec3U, SpirvTy::Vec2U) => {
            let tid = b.ty_id(SpirvTy::Vec2U);
            let res = b.alloc_id();
            push_inst(body, OP_VECTOR_SHUFFLE, &[tid, res, val_id, val_id, 0, 1]);
            Ok(res)
        }
        _ => Err(CompileError::Tier2Required {
            feature: format!("conversion {from:?} -> {to:?}"),
            reason: format!("unsupported implicit coercion {from:?} -> {to:?} requires Tier-2 Metal"),
        }),
    }
}

/// Validates SPIR-V binary framing (magic `0x07230203`, version, ID bound, instruction word counts,
/// `OpMemoryModel`, `OpEntryPoint`, balanced `OpFunction`/`OpFunctionEnd`, and legal Fragment
/// `BuiltIn` decorations).
pub fn validate_spirv_bytes(bytes: &[u8]) -> Result<Vec<u32>, String> {
    if bytes.len() < 20 || bytes.len() % 4 != 0 {
        return Err(format!(
            "invalid SPIR-V byte length {} (must be >=20 and multiple of 4)",
            bytes.len()
        ));
    }
    let mut words = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        words.push(u32::from_le_bytes(chunk.try_into().unwrap()));
    }
    if words[0] != SPIRV_MAGIC {
        return Err(format!("invalid SPIR-V magic: {:#010x}", words[0]));
    }
    let bound = words[3];
    if bound < 2 {
        return Err(format!("invalid SPIR-V ID bound: {bound}"));
    }
    let mut i = 5;
    let mut saw_mem_model = false;
    let mut saw_entry = false;
    let mut exec_model: Option<u32> = None;
    let mut fn_depth = 0usize;
    let mut builtin_decs: Vec<(u32, u32)> = Vec::new();
    while i < words.len() {
        let header = words[i];
        let count = (header >> 16) as usize;
        let opcode = (header & 0xffff) as u16;
        if count == 0 || i + count > words.len() {
            return Err(format!("truncated SPIR-V instruction at word {i} (count={count})"));
        }
        match opcode {
            OP_MEMORY_MODEL => saw_mem_model = true,
            OP_ENTRY_POINT => {
                saw_entry = true;
                if count >= 2 {
                    exec_model = Some(words[i + 1]);
                }
            }
            OP_DECORATE if count >= 4 && words[i + 2] == DEC_BUILTIN => {
                builtin_decs.push((words[i + 1], words[i + 3]));
            }
            OP_FUNCTION => fn_depth += 1,
            OP_FUNCTION_END => {
                if fn_depth == 0 {
                    return Err("unmatched OpFunctionEnd".into());
                }
                fn_depth -= 1;
            }
            _ => {}
        }
        i += count;
    }
    if !saw_mem_model {
        return Err("SPIR-V missing OpMemoryModel".into());
    }
    if !saw_entry {
        return Err("SPIR-V missing OpEntryPoint".into());
    }
    if fn_depth != 0 {
        return Err("SPIR-V unclosed OpFunction".into());
    }
    if exec_model == Some(EXEC_MODEL_FRAGMENT) {
        for (target_id, bi) in builtin_decs {
            if bi == BUILTIN_POSITION {
                return Err(format!(
                    "SPIR-V spec violation: BuiltIn Position (0) on id {target_id} is illegal in Fragment shader (use FragCoord = 15)"
                ));
            }
        }
    }
    Ok(words)
}
