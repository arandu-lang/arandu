use std::borrow::Cow;

use arandu_middle::layout::instantiated_field_type;
use arandu_middle::types::{ArType, Primitive};

use super::{FuncEmitter, ModuleEmitter};

impl<'a> ModuleEmitter<'a> {
    fn tbaa_root_and_char(&self) -> (usize, usize) {
        let cache = self.tbaa_nodes.borrow();
        if let (Some(&root), Some(&char_node)) = (cache.get("__root"), cache.get("omnipotent char"))
        {
            return (root, char_node);
        }
        drop(cache);
        let root = self.alloc_metadata_node(|_| "!{!\"Arandu TBAA\"}".to_owned());
        let char_node =
            self.alloc_metadata_node(|_| format!("!{{!\"omnipotent char\", !{root}, i64 0}}"));
        let char_tag =
            self.alloc_metadata_node(|_| format!("!{{!{char_node}, !{char_node}, i64 0}}"));
        let mut cache = self.tbaa_nodes.borrow_mut();
        cache.insert(Cow::Borrowed("__root"), root);
        cache.insert(Cow::Borrowed("omnipotent char"), char_node);
        cache.insert(Cow::Borrowed("tag:omnipotent char"), char_tag);
        (root, char_node)
    }

    fn tbaa_scalar_type_and_tag(&self, name: &'static str, key: &'static str) -> (usize, usize) {
        let type_cache_key = format!("type:{key}");
        let tag_cache_key = format!("tag:{key}");
        if let (Some(&type_node), Some(&tag_node)) = (
            self.tbaa_nodes.borrow().get(type_cache_key.as_str()),
            self.tbaa_nodes.borrow().get(tag_cache_key.as_str()),
        ) {
            return (type_node, tag_node);
        }
        let (_, char_node) = self.tbaa_root_and_char();
        if name == "omnipotent char" {
            let char_tag = self.tbaa_nodes.borrow()["tag:omnipotent char"];
            return (char_node, char_tag);
        }
        let type_node =
            self.alloc_metadata_node(|_| format!("!{{!\"{name}\", !{char_node}, i64 0}}"));
        let access_tag =
            self.alloc_metadata_node(|_| format!("!{{!{type_node}, !{type_node}, i64 0}}"));
        let mut cache = self.tbaa_nodes.borrow_mut();
        cache.insert(Cow::Owned(type_cache_key), type_node);
        cache.insert(Cow::Owned(tag_cache_key), access_tag);
        (type_node, access_tag)
    }

    fn tbaa_scalar_spec(&self, ty: &ArType) -> Option<(&'static str, &'static str)> {
        let spec = match ty {
            ArType::Primitive(primitive) => match primitive {
                Primitive::Bool => ("bool", "bool"),
                Primitive::I8 | Primitive::U8 | Primitive::Byte => {
                    ("omnipotent char", "omnipotent char")
                }
                Primitive::I16 | Primitive::U16 => ("i16", "i16"),
                Primitive::I32
                | Primitive::U32
                | Primitive::Char
                | Primitive::Int
                | Primitive::Uint => ("i32", "i32"),
                Primitive::I64 | Primitive::U64 => ("i64", "i64"),
                Primitive::ISize | Primitive::USize => {
                    if self.layout.pointer_width() == 4 {
                        ("i32", "i32")
                    } else {
                        ("i64", "i64")
                    }
                }
                Primitive::F32 => ("f32", "f32"),
                Primitive::F64 => ("f64", "f64"),
                Primitive::Float => {
                    if self.layout.data_layout.float.size <= 4 {
                        ("f32", "f32")
                    } else {
                        ("f64", "f64")
                    }
                }
                Primitive::Str | Primitive::Any => return None,
            },
            ArType::Ptr(_)
            | ArType::Ref(_)
            | ArType::RefMut(_)
            | ArType::GenRef
            | ArType::Coroutine(_)
            | ArType::Err
            | ArType::Func(..) => ("ptr", "ptr"),
            _ => return None,
        };
        Some(spec)
    }

    /// Sound scalar/pointer TBAA access tag for loads and stores.
    ///
    /// Byte accesses (`i8`/`u8`/`byte`) map to `"omnipotent char"` so byte-level
    /// serialization and allocator buffers can legally alias any typed access.
    /// Whole aggregates, vectors, and union fields omit TBAA (`None`).
    pub(super) fn tbaa_tag_for_type(&self, ty: &ArType) -> Option<usize> {
        let (name, key) = self.tbaa_scalar_spec(ty)?;
        Some(self.tbaa_scalar_type_and_tag(name, key).1)
    }

    /// Struct-path TBAA access tag for a concrete non-union, non-byte struct field.
    ///
    /// Returns `None` for unions, tagged enums, single-field/ZST structs, or
    /// byte/bool fields so callers fall back cleanly to scalar/no-TBAA.
    pub(super) fn tbaa_field_tag(
        &self,
        owner_ty: &ArType,
        field_offset: u64,
        field_ty: &ArType,
    ) -> Option<usize> {
        let ArType::Named(struct_sym, args) = owner_ty else {
            return None;
        };
        if self.info.is_union(*struct_sym) {
            return None;
        }
        if matches!(
            field_ty,
            ArType::Primitive(Primitive::I8 | Primitive::U8 | Primitive::Byte | Primitive::Bool)
        ) {
            return None;
        }
        let (field_scalar_name, field_scalar_key) = self.tbaa_scalar_spec(field_ty)?;
        let (field_scalar_node, _) =
            self.tbaa_scalar_type_and_tag(field_scalar_name, field_scalar_key);

        let owner_layout = self
            .layout
            .layout_of_type(owner_ty, self.interner, self.info)
            .ok()?;
        if owner_layout.tag_encoding.is_some() {
            return None;
        }
        let fields = self
            .info
            .get_struct_fields_for_type(owner_ty, self.interner)?;
        if fields.len() < 2 {
            return None;
        }

        let (_, char_node) = self.tbaa_root_and_char();
        let mut entries: Vec<(u64, usize)> = Vec::with_capacity(fields.fields.len());
        for f in &fields.fields {
            let off = *owner_layout.field_offsets.get(f.index)?;
            let f_ty_id =
                instantiated_field_type(owner_ty, f.name.as_str(), self.interner, self.info)
                    .unwrap_or(f.ty);
            let f_ar = self.interner.resolve(f_ty_id);
            let f_layout = self
                .layout
                .layout_of_type(&f_ar, self.interner, self.info)
                .ok()?;
            if f_layout.size == 0 {
                return None;
            }
            let type_node = if let Some((sname, skey)) = self.tbaa_scalar_spec(&f_ar) {
                self.tbaa_scalar_type_and_tag(sname, skey).0
            } else {
                char_node
            };
            entries.push((off, type_node));
        }

        entries.sort_by_key(|(off, _)| *off);
        if !entries.windows(2).all(|w| w[0].0 < w[1].0) {
            return None;
        }
        if !entries
            .iter()
            .any(|&(off, node)| off == field_offset && node == field_scalar_node)
        {
            return None;
        }

        let args_key: String = self
            .interner
            .type_args(*args)
            .iter()
            .map(|id| format!("{id:?}"))
            .collect::<Vec<_>>()
            .join(",");
        let sym_key = format!("{}:{}", struct_sym.file_id, struct_sym.local_id.0);
        let struct_key = format!("struct:{sym_key}:{args_key}");
        let tag_key = format!("ftag:{sym_key}:{args_key}:{field_offset}:{field_scalar_key}");
        if let Some(&tag) = self.tbaa_nodes.borrow().get(tag_key.as_str()) {
            return Some(tag);
        }

        let struct_node = if let Some(&node) = self.tbaa_nodes.borrow().get(struct_key.as_str()) {
            node
        } else {
            let raw_name = self
                .symbols
                .try_get(*struct_sym)
                .map_or("struct", |s| s.name.as_str());
            let clean_name: String = raw_name
                .chars()
                .map(|c| if c == '"' || c == '\\' { '_' } else { c })
                .collect();
            let node_name = if args_key.is_empty() {
                clean_name
            } else {
                format!("{clean_name}<{args_key}>")
            };
            let members: Vec<String> = entries
                .iter()
                .map(|(off, node)| format!("!{node}, i64 {off}"))
                .collect();
            let node = self
                .alloc_metadata_node(|_| format!("!{{!\"{node_name}\", {}}}", members.join(", ")));
            self.tbaa_nodes
                .borrow_mut()
                .insert(Cow::Owned(struct_key), node);
            node
        };

        let tag_node = self.alloc_metadata_node(|_| {
            format!("!{{!{struct_node}, !{field_scalar_node}, i64 {field_offset}}}")
        });
        self.tbaa_nodes
            .borrow_mut()
            .insert(Cow::Owned(tag_key), tag_node);
        Some(tag_node)
    }
}

impl<'a, 'm> FuncEmitter<'a, 'm> {
    pub(super) fn mem_metadata_suffix(&self, ty: &ArType) -> String {
        let mut out = self.mem_alias_suffix();
        if let Some(tag_id) = self.module.tbaa_tag_for_type(ty) {
            out.push_str(&format!(", !tbaa !{tag_id}"));
        }
        out
    }

    pub(super) fn mem_field_metadata_suffix(
        &self,
        owner: Option<&(ArType, u64)>,
        ty: &ArType,
    ) -> String {
        if let Some((owner_ty, offset)) = owner
            && let Some(tag_id) = self.module.tbaa_field_tag(owner_ty, *offset, ty)
        {
            let mut out = self.mem_alias_suffix();
            out.push_str(&format!(", !tbaa !{tag_id}"));
            return out;
        }
        self.mem_metadata_suffix(ty)
    }
}
