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
        cache.insert("__root", root);
        cache.insert("omnipotent char", char_node);
        cache.insert("tag:omnipotent char", char_tag);
        (root, char_node)
    }

    fn tbaa_scalar_tag(&self, name: &'static str, tag_key: &'static str) -> usize {
        if let Some(&tag) = self.tbaa_nodes.borrow().get(tag_key) {
            return tag;
        }
        if name == "omnipotent char" {
            let _ = self.tbaa_root_and_char();
            return self.tbaa_nodes.borrow()["tag:omnipotent char"];
        }
        let (_, char_node) = self.tbaa_root_and_char();
        let type_node =
            self.alloc_metadata_node(|_| format!("!{{!\"{name}\", !{char_node}, i64 0}}"));
        let access_tag =
            self.alloc_metadata_node(|_| format!("!{{!{type_node}, !{type_node}, i64 0}}"));
        self.tbaa_nodes.borrow_mut().insert(tag_key, access_tag);
        access_tag
    }

    /// Sound scalar/pointer TBAA access tag for loads and stores.
    ///
    /// Byte accesses (`i8`/`u8`/`byte`) map to `"omnipotent char"` so byte-level
    /// serialization and allocator buffers can legally alias any typed access.
    /// Whole aggregates, vectors, and union fields omit TBAA (`None`).
    pub(super) fn tbaa_tag_for_type(&self, ty: &ArType) -> Option<usize> {
        let (name, tag_key) = match ty {
            ArType::Primitive(primitive) => match primitive {
                Primitive::Bool => ("bool", "tag:bool"),
                Primitive::I8 | Primitive::U8 | Primitive::Byte => {
                    ("omnipotent char", "tag:omnipotent char")
                }
                Primitive::I16 | Primitive::U16 => ("i16", "tag:i16"),
                Primitive::I32
                | Primitive::U32
                | Primitive::Char
                | Primitive::Int
                | Primitive::Uint => ("i32", "tag:i32"),
                Primitive::I64 | Primitive::U64 => ("i64", "tag:i64"),
                Primitive::ISize | Primitive::USize => {
                    if self.layout.pointer_width() == 4 {
                        ("i32", "tag:i32")
                    } else {
                        ("i64", "tag:i64")
                    }
                }
                Primitive::F32 => ("f32", "tag:f32"),
                Primitive::F64 => ("f64", "tag:f64"),
                Primitive::Float => {
                    if self.layout.data_layout.float.size <= 4 {
                        ("f32", "tag:f32")
                    } else {
                        ("f64", "tag:f64")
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
            | ArType::Func(..) => ("ptr", "tag:ptr"),
            _ => return None,
        };
        Some(self.tbaa_scalar_tag(name, tag_key))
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
}
