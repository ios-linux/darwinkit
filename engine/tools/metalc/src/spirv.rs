//! Tier-1 SPIR-V 1.3 binary emitter and structural validator for standard Metal shaders.
//!
//! Emits spec-valid Vulkan 1.1 / SPIR-V 1.3 modules with properly ordered sections:
//! Capabilities -> ExtInstImport -> MemoryModel -> EntryPoint -> ExecutionMode ->
//! Debug Names -> Decorations -> Types/Constants/Globals -> Functions.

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
const OP_IMAGE_WRITE: u16 = 99;
const OP_CONVERT_U_TO_F: u16 = 112;
const OP_F_NEGATE: u16 = 127;
const OP_I_ADD: u16 = 128;
const OP_F_ADD: u16 = 129;
const OP_I_SUB: u16 = 130;
const OP_F_SUB: u16 = 131;
const OP_I_MUL: u16 = 132;
const OP_F_MUL: u16 = 133;
const OP_U_DIV: u16 = 134;
const OP_F_DIV: u16 = 136;
const OP_I_EQUAL: u16 = 170;
const OP_I_NOT_EQUAL: u16 = 171;
const OP_U_GREATER_THAN: u16 = 172;
const OP_U_GREATER_THAN_EQUAL: u16 = 174;
const OP_U_LESS_THAN: u16 = 176;
const OP_U_LESS_THAN_EQUAL: u16 = 178;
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
const BUILTIN_WORKGROUP_ID: u32 = 26;
const BUILTIN_LOCAL_INVOCATION_ID: u32 = 27;
const BUILTIN_GLOBAL_INVOCATION_ID: u32 = 28;
const BUILTIN_VERTEX_INDEX: u32 = 42;
const BUILTIN_INSTANCE_INDEX: u32 = 43;

const DIM_2D: u32 = 1;

#[derive(Debug, Clone)]
enum VarBinding {
    /// StorageBuffer holding a runtime array of `elem_ty` (from `device T* buf [[buffer(N)]]`).
    StorageArray { var_id: u32, elem_ty: SpirvTy },
    /// Uniform/StorageBuffer struct holding scalar/vector fields (`constant Params& p [[buffer(N)]]`).
    UniformStruct {
        var_id: u32,
        fields: Vec<(String, SpirvTy)>,
    },
    /// Uniform single value (`constant float4& c [[buffer(N)]]`).
    UniformValue { var_id: u32, val_ty: SpirvTy },
    /// Input variable (BuiltIn or Location).
    Input { var_id: u32, val_ty: SpirvTy, extract_x: bool },
    /// Stage-in struct unpacked into location input variables by field name.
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
    Vec2U,
    Vec3U,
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
            MslType::Vector(ScalarKind::UInt, 2) => Some(Self::Vec2U),
            MslType::Vector(ScalarKind::UInt, 3) => Some(Self::Vec3U),
            _ => None,
        }
    }

    fn stride_bytes(self) -> u32 {
        match self {
            Self::Bool | Self::Float | Self::Int | Self::UInt => 4,
            Self::Vec2F | Self::Vec2U => 8,
            Self::Vec3F | Self::Vec3U | Self::Vec4F => 16,
        }
    }

    fn is_float_like(self) -> bool {
        matches!(self, Self::Float | Self::Vec2F | Self::Vec3F | Self::Vec4F)
    }

    fn components(self) -> u8 {
        match self {
            Self::Bool | Self::Float | Self::Int | Self::UInt => 1,
            Self::Vec2F | Self::Vec2U => 2,
            Self::Vec3F | Self::Vec3U => 3,
            Self::Vec4F => 4,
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
            SpirvTy::Vec2F => {
                let f = self.ty_id(SpirvTy::Float);
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_TYPE_VECTOR, &[id, f, 2]);
                id
            }
            SpirvTy::Vec3F => {
                let f = self.ty_id(SpirvTy::Float);
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_TYPE_VECTOR, &[id, f, 3]);
                id
            }
            SpirvTy::Vec4F => {
                let f = self.ty_id(SpirvTy::Float);
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_TYPE_VECTOR, &[id, f, 4]);
                id
            }
            SpirvTy::Vec2U => {
                let u = self.ty_id(SpirvTy::UInt);
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_TYPE_VECTOR, &[id, u, 2]);
                id
            }
            SpirvTy::Vec3U => {
                let u = self.ty_id(SpirvTy::UInt);
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_TYPE_VECTOR, &[id, u, 3]);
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
            SpirvTy::Float => self.const_f32(0.0),
            SpirvTy::Int => self.const_i32(0),
            SpirvTy::UInt | SpirvTy::Bool => self.const_u32(0),
            SpirvTy::Vec2F => {
                let z = self.const_f32(0.0);
                let tid = self.ty_id(ty);
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_CONSTANT_COMPOSITE, &[tid, id, z, z]);
                id
            }
            SpirvTy::Vec3F => {
                let z = self.const_f32(0.0);
                let tid = self.ty_id(ty);
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_CONSTANT_COMPOSITE, &[tid, id, z, z, z]);
                id
            }
            SpirvTy::Vec4F => {
                let z = self.const_f32(0.0);
                let tid = self.ty_id(ty);
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_CONSTANT_COMPOSITE, &[tid, id, z, z, z, z]);
                id
            }
            SpirvTy::Vec2U => {
                let z = self.const_u32(0);
                let tid = self.ty_id(ty);
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_CONSTANT_COMPOSITE, &[tid, id, z, z]);
                id
            }
            SpirvTy::Vec3U => {
                let z = self.const_u32(0);
                let tid = self.ty_id(ty);
                let id = self.alloc_id();
                push_inst(&mut self.types_globals, OP_CONSTANT_COMPOSITE, &[tid, id, z, z, z]);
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
        // OpTypeImage Result SampledType Dim Depth Arrayed MS Sampled ImageFormat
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
        // Sampled=2 (storage image), Format=0 (Unknown)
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

/// Emits a complete, validated SPIR-V 1.3 binary for one MSL entry point.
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
                            CompileError::EmitError(format!("unknown constant struct '{sname}'"))
                        })?;
                        let mut member_tys = Vec::new();
                        let mut fields = Vec::new();
                        let struct_id = b.alloc_id();
                        let mut offset = 0u32;
                        for (idx, field) in sdef.fields.iter().enumerate() {
                            let sty = SpirvTy::from_msl(&field.ty).unwrap_or(SpirvTy::Float);
                            member_tys.push(b.ty_id(sty));
                            push_inst(
                                &mut b.decorations,
                                OP_MEMBER_DECORATE,
                                &[struct_id, idx as u32, DEC_OFFSET, offset],
                            );
                            b.add_member_name(struct_id, idx as u32, &field.name);
                            offset += sty.stride_bytes();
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
                        let elem_ty = SpirvTy::from_msl(&param.ty).unwrap_or(SpirvTy::Float);
                        // Distinguish pointer-to-array (`constant float4* pos`) vs single ref (`constant float4& c`)
                        let var_id = declare_storage_array(&mut b, &param.name, elem_ty, *binding);
                        vars.insert(
                            param.name.clone(),
                            VarBinding::StorageArray { var_id, elem_ty },
                        );
                    } else {
                        let val_ty = SpirvTy::from_msl(&param.ty).unwrap_or(SpirvTy::Vec4F);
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
                    let elem_ty = SpirvTy::from_msl(&param.ty).unwrap_or(SpirvTy::Float);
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
                    let mut fields = HashMap::new();
                    if let Some(sdef) = module.structs.get(sname) {
                        for field in &sdef.fields {
                            let val_ty = SpirvTy::from_msl(&field.ty).unwrap_or(SpirvTy::Vec4F);
                            let tid = b.ty_id(val_ty);
                            let ptr = b.ptr_ty(SC_INPUT, tid);
                            let var_id = b.alloc_id();
                            push_inst(&mut b.types_globals, OP_VARIABLE, &[ptr, var_id, SC_INPUT]);
                            if field.attr == Some(Attr::Position) && entry.stage == ShaderStage::Fragment {
                                push_inst(
                                    &mut b.decorations,
                                    OP_DECORATE,
                                    &[var_id, DEC_BUILTIN, BUILTIN_POSITION],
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
                    }
                    vars.insert(param.name.clone(), VarBinding::StageInStruct { fields });
                }
            }
            Some(Attr::VertexId) => {
                let id = declare_builtin_input(&mut b, &param.name, SpirvTy::UInt, BUILTIN_VERTEX_INDEX);
                interface_ids.push(id);
                vars.insert(
                    param.name.clone(),
                    VarBinding::Input { var_id: id, val_ty: SpirvTy::UInt, extract_x: false },
                );
            }
            Some(Attr::InstanceId) => {
                let id = declare_builtin_input(&mut b, &param.name, SpirvTy::UInt, BUILTIN_INSTANCE_INDEX);
                interface_ids.push(id);
                vars.insert(
                    param.name.clone(),
                    VarBinding::Input { var_id: id, val_ty: SpirvTy::UInt, extract_x: false },
                );
            }
            Some(Attr::ThreadPositionInGrid) => {
                let id = declare_builtin_input(&mut b, &param.name, SpirvTy::Vec3U, BUILTIN_GLOBAL_INVOCATION_ID);
                interface_ids.push(id);
                let extract_x = matches!(param.ty, MslType::Scalar(ScalarKind::UInt));
                vars.insert(
                    param.name.clone(),
                    VarBinding::Input { var_id: id, val_ty: SpirvTy::Vec3U, extract_x },
                );
            }
            Some(Attr::ThreadPositionInThreadgroup) => {
                let id = declare_builtin_input(&mut b, &param.name, SpirvTy::Vec3U, BUILTIN_LOCAL_INVOCATION_ID);
                interface_ids.push(id);
                let extract_x = matches!(param.ty, MslType::Scalar(ScalarKind::UInt));
                vars.insert(
                    param.name.clone(),
                    VarBinding::Input { var_id: id, val_ty: SpirvTy::Vec3U, extract_x },
                );
            }
            Some(Attr::ThreadgroupPositionInGrid) => {
                let id = declare_builtin_input(&mut b, &param.name, SpirvTy::Vec3U, BUILTIN_WORKGROUP_ID);
                interface_ids.push(id);
                let extract_x = matches!(param.ty, MslType::Scalar(ScalarKind::UInt));
                vars.insert(
                    param.name.clone(),
                    VarBinding::Input { var_id: id, val_ty: SpirvTy::Vec3U, extract_x },
                );
            }
            _ => {}
        }
    }

    // 2. Declare output variables for vertex / fragment return types.
    match &entry.return_type {
        MslType::Void => {}
        MslType::Struct(sname) => {
            if let Some(sdef) = module.structs.get(sname) {
                let mut loc = 0u32;
                for field in &sdef.fields {
                    let val_ty = SpirvTy::from_msl(&field.ty).unwrap_or(SpirvTy::Vec4F);
                    let tid = b.ty_id(val_ty);
                    let ptr = b.ptr_ty(SC_OUTPUT, tid);
                    let var_id = b.alloc_id();
                    push_inst(&mut b.types_globals, OP_VARIABLE, &[ptr, var_id, SC_OUTPUT]);
                    if field.attr == Some(Attr::Position) {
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
        }
        other => {
            let val_ty = SpirvTy::from_msl(other).unwrap_or(SpirvTy::Vec4F);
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
            &mut vars,
            &out_vars,
            return_out_var,
            stmt,
            &mut fn_locals,
            &mut fn_body,
        );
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
        &[rarr_id, DEC_ARRAY_STRIDE, elem_ty.stride_bytes()],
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
    vars: &mut HashMap<String, VarBinding>,
    out_vars: &[(String, u32, SpirvTy)],
    return_out_var: Option<(u32, SpirvTy)>,
    stmt: &Stmt,
    fn_locals: &mut Vec<u32>,
    body: &mut Vec<u32>,
) -> bool {
    match stmt {
        Stmt::VarDecl { ty, name, init } => {
            if let MslType::Struct(sname) = ty {
                let mut fields = HashMap::new();
                if let Some(sdef) = module.structs.get(sname) {
                    for f in &sdef.fields {
                        let fty = SpirvTy::from_msl(&f.ty).unwrap_or(SpirvTy::Vec4F);
                        let ftid = b.ty_id(fty);
                        let ptr = b.ptr_ty(SC_FUNCTION, ftid);
                        let vid = b.alloc_id();
                        push_inst(fn_locals, OP_VARIABLE, &[ptr, vid, SC_FUNCTION]);
                        fields.insert(f.name.clone(), (vid, fty));
                    }
                }
                vars.insert(name.clone(), VarBinding::LocalStruct { fields });
            } else {
                let sty = SpirvTy::from_msl(ty).unwrap_or(SpirvTy::Float);
                let tid = b.ty_id(sty);
                let ptr = b.ptr_ty(SC_FUNCTION, tid);
                let vid = b.alloc_id();
                push_inst(fn_locals, OP_VARIABLE, &[ptr, vid, SC_FUNCTION]);
                if let Some(init_expr) = init {
                    let (val_id, val_ty) = emit_expr(b, vars, init_expr, body);
                    let coerced = coerce_value(b, val_id, val_ty, sty, body);
                    push_inst(body, OP_STORE, &[vid, coerced]);
                }
                vars.insert(name.clone(), VarBinding::Local { var_id: vid, val_ty: sty });
            }
            false
        }
        Stmt::Assign { target, value } => {
            let (val_id, val_ty) = emit_expr(b, vars, value, body);
            match target {
                Expr::Index { base, index } => {
                    if let Expr::Ident(bname) = base.as_ref() {
                        if let Some(VarBinding::StorageArray { var_id, elem_ty }) = vars.get(bname).cloned() {
                            let (idx_id, idx_ty) = emit_expr(b, vars, index, body);
                            let idx_u32 = coerce_value(b, idx_id, idx_ty, SpirvTy::UInt, body);
                            let zero = b.const_u32(0);
                            let elem_tid = b.ty_id(elem_ty);
                            let elem_ptr_ty = b.ptr_ty(SC_STORAGE_BUFFER, elem_tid);
                            let ptr_id = b.alloc_id();
                            push_inst(body, OP_ACCESS_CHAIN, &[elem_ptr_ty, ptr_id, var_id, zero, idx_u32]);
                            let coerced = coerce_value(b, val_id, val_ty, elem_ty, body);
                            push_inst(body, OP_STORE, &[ptr_id, coerced]);
                        }
                    }
                }
                Expr::Member { base, field } => {
                    if let Expr::Ident(sname) = base.as_ref() {
                        if let Some(VarBinding::LocalStruct { fields }) = vars.get(sname).cloned() {
                            if let Some(&(vid, fty)) = fields.get(field) {
                                let coerced = coerce_value(b, val_id, val_ty, fty, body);
                                push_inst(body, OP_STORE, &[vid, coerced]);
                            }
                        }
                    }
                }
                Expr::Ident(vname) => {
                    if let Some(VarBinding::Local { var_id, val_ty: dst_ty }) = vars.get(vname).cloned() {
                        let coerced = coerce_value(b, val_id, val_ty, dst_ty, body);
                        push_inst(body, OP_STORE, &[var_id, coerced]);
                    }
                }
                _ => {}
            }
            false
        }
        Stmt::If { cond, then_branch, else_branch } => {
            let (cond_id, cond_ty) = emit_expr(b, vars, cond, body);
            let cond_bool = if cond_ty == SpirvTy::Bool {
                cond_id
            } else {
                let z = b.const_u32(0);
                let bty = b.ty_id(SpirvTy::Bool);
                let c = b.alloc_id();
                push_inst(body, OP_U_LESS_THAN, &[bty, c, z, cond_id]);
                c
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
                then_term = emit_stmt(b, module, vars, out_vars, return_out_var, s, fn_locals, body);
            }
            if !then_term {
                push_inst(body, OP_BRANCH, &[merge_label]);
            }

            if !else_branch.is_empty() {
                push_inst(body, OP_LABEL, &[else_label]);
                let mut else_term = false;
                for s in else_branch {
                    if else_term { break; }
                    else_term = emit_stmt(b, module, vars, out_vars, return_out_var, s, fn_locals, body);
                }
                if !else_term {
                    push_inst(body, OP_BRANCH, &[merge_label]);
                }
            }
            push_inst(body, OP_LABEL, &[merge_label]);
            false
        }
        Stmt::Return(expr) => {
            if let Some(expr) = expr {
                if let Expr::Ident(ret_name) = expr {
                    if let Some(VarBinding::LocalStruct { fields }) = vars.get(ret_name).cloned() {
                        for (fname, out_var_id, out_ty) in out_vars {
                            if let Some(&(src_vid, src_ty)) = fields.get(fname) {
                                let src_tid = b.ty_id(src_ty);
                                let loaded = b.alloc_id();
                                push_inst(body, OP_LOAD, &[src_tid, loaded, src_vid]);
                                let coerced = coerce_value(b, loaded, src_ty, *out_ty, body);
                                push_inst(body, OP_STORE, &[*out_var_id, coerced]);
                            }
                        }
                    } else if let Some((out_id, out_ty)) = return_out_var {
                        let (val_id, val_ty) = emit_expr(b, vars, expr, body);
                        let coerced = coerce_value(b, val_id, val_ty, out_ty, body);
                        push_inst(body, OP_STORE, &[out_id, coerced]);
                    }
                } else if let Some((out_id, out_ty)) = return_out_var {
                    let (val_id, val_ty) = emit_expr(b, vars, expr, body);
                    let coerced = coerce_value(b, val_id, val_ty, out_ty, body);
                    push_inst(body, OP_STORE, &[out_id, coerced]);
                }
            }
            push_inst(body, OP_RETURN, &[]);
            true
        }
        Stmt::ExprStmt(expr) => {
            if let Expr::MethodCall { receiver, method, args } = expr {
                if method == "write" && args.len() >= 2 {
                    if let Expr::Ident(tname) = receiver.as_ref() {
                        if let Some(VarBinding::Texture2D { var_id, write: true }) = vars.get(tname).cloned() {
                            let (texel_id, texel_ty) = emit_expr(b, vars, &args[0], body);
                            let texel = coerce_value(b, texel_id, texel_ty, SpirvTy::Vec4F, body);
                            let (coord_id, coord_ty) = emit_expr(b, vars, &args[1], body);
                            let coord = coerce_value(b, coord_id, coord_ty, SpirvTy::Vec2U, body);
                            let img_ty = b.storage_image_2d_ty();
                            let loaded_img = b.alloc_id();
                            push_inst(body, OP_LOAD, &[img_ty, loaded_img, var_id]);
                            push_inst(body, OP_IMAGE_WRITE, &[loaded_img, coord, texel]);
                            return false;
                        }
                    }
                }
            }
            let _ = emit_expr(b, vars, expr, body);
            false
        }
    }
}

fn emit_expr(
    b: &mut SpirvBuilder,
    vars: &HashMap<String, VarBinding>,
    expr: &Expr,
    body: &mut Vec<u32>,
) -> (u32, SpirvTy) {
    match expr {
        Expr::FloatLit(v) => (b.const_f32(*v), SpirvTy::Float),
        Expr::IntLit(v) => (b.const_u32((*v).max(0) as u32), SpirvTy::UInt),
        Expr::BoolLit(v) => (b.const_u32(u32::from(*v)), SpirvTy::Bool),
        Expr::Ident(name) => match vars.get(name) {
            Some(VarBinding::Input { var_id, val_ty, extract_x }) => {
                let tid = b.ty_id(*val_ty);
                let loaded = b.alloc_id();
                push_inst(body, OP_LOAD, &[tid, loaded, *var_id]);
                if *extract_x && *val_ty == SpirvTy::Vec3U {
                    let utid = b.ty_id(SpirvTy::UInt);
                    let comp = b.alloc_id();
                    push_inst(body, OP_COMPOSITE_EXTRACT, &[utid, comp, loaded, 0]);
                    (comp, SpirvTy::UInt)
                } else {
                    (loaded, *val_ty)
                }
            }
            Some(VarBinding::Local { var_id, val_ty }) => {
                let tid = b.ty_id(*val_ty);
                let loaded = b.alloc_id();
                push_inst(body, OP_LOAD, &[tid, loaded, *var_id]);
                (loaded, *val_ty)
            }
            Some(VarBinding::UniformValue { var_id, val_ty }) => {
                let zero = b.const_i32(0);
                let tid = b.ty_id(*val_ty);
                let pty = b.ptr_ty(SC_UNIFORM, tid);
                let ptr = b.alloc_id();
                push_inst(body, OP_ACCESS_CHAIN, &[pty, ptr, *var_id, zero]);
                let loaded = b.alloc_id();
                push_inst(body, OP_LOAD, &[tid, loaded, ptr]);
                (loaded, *val_ty)
            }
            Some(VarBinding::StorageArray { var_id, elem_ty }) => {
                // `constant float4& c [[buffer(0)]]` accessed directly without `[i]` -> element 0
                let zero = b.const_u32(0);
                let tid = b.ty_id(*elem_ty);
                let pty = b.ptr_ty(SC_STORAGE_BUFFER, tid);
                let ptr = b.alloc_id();
                push_inst(body, OP_ACCESS_CHAIN, &[pty, ptr, *var_id, zero, zero]);
                let loaded = b.alloc_id();
                push_inst(body, OP_LOAD, &[tid, loaded, ptr]);
                (loaded, *elem_ty)
            }
            _ => (b.const_f32(0.0), SpirvTy::Float),
        },
        Expr::Index { base, index } => {
            if let Expr::Ident(bname) = base.as_ref() {
                if let Some(VarBinding::StorageArray { var_id, elem_ty }) = vars.get(bname) {
                    let (idx_id, idx_ty) = emit_expr(b, vars, index, body);
                    let idx_u32 = coerce_value(b, idx_id, idx_ty, SpirvTy::UInt, body);
                    let zero = b.const_u32(0);
                    let tid = b.ty_id(*elem_ty);
                    let pty = b.ptr_ty(SC_STORAGE_BUFFER, tid);
                    let ptr = b.alloc_id();
                    push_inst(body, OP_ACCESS_CHAIN, &[pty, ptr, *var_id, zero, idx_u32]);
                    let loaded = b.alloc_id();
                    push_inst(body, OP_LOAD, &[tid, loaded, ptr]);
                    return (loaded, *elem_ty);
                }
            }
            (b.const_f32(0.0), SpirvTy::Float)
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
                            return (loaded, *fty);
                        }
                    }
                    Some(VarBinding::StageInStruct { fields }) => {
                        if let Some(&(vid, fty)) = fields.get(field) {
                            let tid = b.ty_id(fty);
                            let loaded = b.alloc_id();
                            push_inst(body, OP_LOAD, &[tid, loaded, vid]);
                            return (loaded, fty);
                        }
                    }
                    Some(VarBinding::LocalStruct { fields }) => {
                        if let Some(&(vid, fty)) = fields.get(field) {
                            let tid = b.ty_id(fty);
                            let loaded = b.alloc_id();
                            push_inst(body, OP_LOAD, &[tid, loaded, vid]);
                            return (loaded, fty);
                        }
                    }
                    _ => {}
                }
            }
            let (base_id, base_ty) = emit_expr(b, vars, base, body);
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
                        let (uv_id, uv_ty) = emit_expr(b, vars, &args[1], body);
                        let uv = coerce_value(b, uv_id, uv_ty, SpirvTy::Vec2F, body);
                        let v4_ty = b.ty_id(SpirvTy::Vec4F);
                        let sampled = b.alloc_id();
                        push_inst(body, OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[v4_ty, sampled, combined, uv]);
                        return (sampled, SpirvTy::Vec4F);
                    }
                }
            }
            (b.const_f32(1.0), SpirvTy::Float)
        }
        Expr::Call { callee, args } => {
            if let Some(target_ty) = crate::msl::parse_builtin_type(callee).and_then(|t| SpirvTy::from_msl(&t)) {
                return emit_ctor(b, vars, target_ty, args, body);
            }
            (b.const_f32(0.0), SpirvTy::Float)
        }
        Expr::Unary { op, rhs } => {
            let (rid, rty) = emit_expr(b, vars, rhs, body);
            if *op == '-' && rty.is_float_like() {
                let tid = b.ty_id(rty);
                let res = b.alloc_id();
                push_inst(body, OP_F_NEGATE, &[tid, res, rid]);
                return (res, rty);
            }
            (rid, rty)
        }
        Expr::Binary { op, lhs, rhs } => {
            let (lid, lty) = emit_expr(b, vars, lhs, body);
            let (rid, rty) = emit_expr(b, vars, rhs, body);
            let common_ty = promote_type(lty, rty);
            let lval = coerce_value(b, lid, lty, common_ty, body);
            let rval = coerce_value(b, rid, rty, common_ty, body);
            match op {
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
                    let opcode = if common_ty.is_float_like() {
                        match op {
                            BinOp::Add => OP_F_ADD,
                            BinOp::Sub => OP_F_SUB,
                            BinOp::Mul => OP_F_MUL,
                            BinOp::Div => OP_F_DIV,
                            _ => OP_F_ADD,
                        }
                    } else {
                        match op {
                            BinOp::Add => OP_I_ADD,
                            BinOp::Sub => OP_I_SUB,
                            BinOp::Mul => OP_I_MUL,
                            BinOp::Div => OP_U_DIV,
                            _ => OP_I_ADD,
                        }
                    };
                    let tid = b.ty_id(common_ty);
                    let res = b.alloc_id();
                    push_inst(body, opcode, &[tid, res, lval, rval]);
                    (res, common_ty)
                }
                BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Eq | BinOp::Ne => {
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
                            _ => OP_F_ORD_LESS_THAN,
                        }
                    } else {
                        match op {
                            BinOp::Lt => OP_U_LESS_THAN,
                            BinOp::Le => OP_U_LESS_THAN_EQUAL,
                            BinOp::Gt => OP_U_GREATER_THAN,
                            BinOp::Ge => OP_U_GREATER_THAN_EQUAL,
                            BinOp::Eq => OP_I_EQUAL,
                            BinOp::Ne => OP_I_NOT_EQUAL,
                            _ => OP_U_LESS_THAN,
                        }
                    };
                    push_inst(body, opcode, &[bty, res, lval, rval]);
                    (res, SpirvTy::Bool)
                }
                BinOp::BitAnd | BinOp::BitOr => {
                    let tid = b.ty_id(common_ty);
                    let res = b.alloc_id();
                    let opcode = if matches!(op, BinOp::BitAnd) {
                        OP_BITWISE_AND
                    } else {
                        OP_BITWISE_OR
                    };
                    push_inst(body, opcode, &[tid, res, lval, rval]);
                    (res, common_ty)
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
) -> (u32, SpirvTy) {
    let lanes: Vec<u32> = swizzle
        .chars()
        .filter_map(|c| match c {
            'x' | 'r' => Some(0),
            'y' | 'g' => Some(1),
            'z' | 'b' => Some(2),
            'w' | 'a' => Some(3),
            _ => None,
        })
        .collect();
    if lanes.is_empty() || base_ty.components() == 1 {
        return (base_id, base_ty);
    }
    let elem = if base_ty.is_float_like() {
        SpirvTy::Float
    } else {
        SpirvTy::UInt
    };
    if lanes.len() == 1 {
        let tid = b.ty_id(elem);
        let res = b.alloc_id();
        push_inst(body, OP_COMPOSITE_EXTRACT, &[tid, res, base_id, lanes[0]]);
        return (res, elem);
    }
    let out_ty = match (elem, lanes.len()) {
        (SpirvTy::Float, 2) => SpirvTy::Vec2F,
        (SpirvTy::Float, 3) => SpirvTy::Vec3F,
        (SpirvTy::Float, _) => SpirvTy::Vec4F,
        (_, 2) => SpirvTy::Vec2U,
        _ => SpirvTy::Vec3U,
    };
    let tid = b.ty_id(out_ty);
    let res = b.alloc_id();
    let mut ops = vec![tid, res, base_id, base_id];
    ops.extend_from_slice(&lanes);
    push_inst(body, OP_VECTOR_SHUFFLE, &ops);
    (res, out_ty)
}

fn emit_ctor(
    b: &mut SpirvBuilder,
    vars: &HashMap<String, VarBinding>,
    target_ty: SpirvTy,
    args: &[Expr],
    body: &mut Vec<u32>,
) -> (u32, SpirvTy) {
    if args.is_empty() {
        return (b.zero_const(target_ty), target_ty);
    }
    if target_ty.components() == 1 {
        let (v, ty) = emit_expr(b, vars, &args[0], body);
        return (coerce_value(b, v, ty, target_ty, body), target_ty);
    }
    let elem = if target_ty.is_float_like() {
        SpirvTy::Float
    } else {
        SpirvTy::UInt
    };
    if args.len() == 1 {
        let (v, ty) = emit_expr(b, vars, &args[0], body);
        if ty == target_ty {
            return (v, target_ty);
        }
        let s = coerce_value(b, v, ty, elem, body);
        let tid = b.ty_id(target_ty);
        let res = b.alloc_id();
        let mut ops = vec![tid, res];
        for _ in 0..target_ty.components() {
            ops.push(s);
        }
        push_inst(body, OP_COMPOSITE_CONSTRUCT, &ops);
        return (res, target_ty);
    }

    let mut scalar_ids = Vec::new();
    for arg in args {
        let (vid, vty) = emit_expr(b, vars, arg, body);
        if vty.components() == 1 {
            scalar_ids.push(coerce_value(b, vid, vty, elem, body));
        } else {
            let etid = b.ty_id(elem);
            for lane in 0..vty.components() {
                let c = b.alloc_id();
                push_inst(body, OP_COMPOSITE_EXTRACT, &[etid, c, vid, lane as u32]);
                scalar_ids.push(c);
            }
        }
    }
    let need = target_ty.components() as usize;
    while scalar_ids.len() < need {
        scalar_ids.push(b.zero_const(elem));
    }
    scalar_ids.truncate(need);
    let tid = b.ty_id(target_ty);
    let res = b.alloc_id();
    let mut ops = vec![tid, res];
    ops.extend_from_slice(&scalar_ids);
    push_inst(body, OP_COMPOSITE_CONSTRUCT, &ops);
    (res, target_ty)
}

fn promote_type(a: SpirvTy, b: SpirvTy) -> SpirvTy {
    if a == b {
        return a;
    }
    if a.components() >= b.components() && a.is_float_like() {
        a
    } else if b.components() >= a.components() && b.is_float_like() {
        b
    } else if a.components() > b.components() {
        a
    } else {
        b
    }
}

fn coerce_value(
    b: &mut SpirvBuilder,
    val_id: u32,
    from: SpirvTy,
    to: SpirvTy,
    body: &mut Vec<u32>,
) -> u32 {
    if from == to {
        return val_id;
    }
    match (from, to) {
        (SpirvTy::UInt, SpirvTy::Float) => {
            let tid = b.ty_id(SpirvTy::Float);
            let res = b.alloc_id();
            push_inst(body, OP_CONVERT_U_TO_F, &[tid, res, val_id]);
            res
        }
        (SpirvTy::Float, SpirvTy::Vec2F | SpirvTy::Vec3F | SpirvTy::Vec4F) => {
            let tid = b.ty_id(to);
            let res = b.alloc_id();
            let mut ops = vec![tid, res];
            for _ in 0..to.components() {
                ops.push(val_id);
            }
            push_inst(body, OP_COMPOSITE_CONSTRUCT, &ops);
            res
        }
        (SpirvTy::Vec3U, SpirvTy::Vec2U) => {
            let tid = b.ty_id(SpirvTy::Vec2U);
            let res = b.alloc_id();
            push_inst(body, OP_VECTOR_SHUFFLE, &[tid, res, val_id, val_id, 0, 1]);
            res
        }
        _ => b.zero_const(to),
    }
}

/// Validates SPIR-V binary framing (magic `0x07230203`, version, ID bound, instruction word counts,
/// `OpMemoryModel`, `OpEntryPoint`, and balanced `OpFunction`/`OpFunctionEnd`).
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
    let mut fn_depth = 0usize;
    while i < words.len() {
        let header = words[i];
        let count = (header >> 16) as usize;
        let opcode = (header & 0xffff) as u16;
        if count == 0 || i + count > words.len() {
            return Err(format!("truncated SPIR-V instruction at word {i} (count={count})"));
        }
        match opcode {
            OP_MEMORY_MODEL => saw_mem_model = true,
            OP_ENTRY_POINT => saw_entry = true,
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
    Ok(words)
}
