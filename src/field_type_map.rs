//! フィールド名 → 型の逆引き表
//!
//! メンバーアクセス (`x->flags` など) の左辺の struct を特定できないときに、
//! フィールド名だけから型を引くためのフォールバック表。
//!
//! 表の中身は Phase 2 の産物 (`RustDeclDict` と `FieldsDict`) だけで決まるので、
//! Phase 2 の最後に 1 度だけ組み立てて `InferResult::field_types` に載せ、
//! Phase 3 (`RustCodegen`) は参照で引く。0.1.16 までは `RustCodegen` を作る
//! たび (= 関数 1 個ごと) に組み立て直しており、実行時間の 6 割を占めていた
//! (doc/plan/macrogen-performance-plan.md の Step 1)。
//!
//! 名前だけで型を決めるのは推測である。struct を特定できる場合は
//! `FieldsDict::member_type` の方を先に引くこと。

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use crate::fields_dict::FieldsDict;
use crate::intern::StringInterner;
use crate::rust_decl::RustDeclDict;
use crate::unified_type::UnifiedType;

/// フィールド名 → 型の逆引き表。2 層を持つ。
///
/// - **bindings のみ**: bindings.rs の struct フィールドと bitfield getter。
///   その名前を持つ全 struct で型が一致するものだけを登録する
///   (型が割れる名前は引けない)。
/// - **マージ済み**: 上の層に、`FieldsDict` の struct メンバー (C ヘッダ由来。
///   bindings.rs に無い `body_details` などを含む) を足したもの。
///   bindings 側に既にある名前は bindings を優先し、無い名前は
///   **struct 名の文字列順で最初に見つかった型**を採る (先勝ち)。
///
/// どちらの層を引くかは `RustCodegen` 側が決める
/// (`RustCodegen::with_fields_dict` を呼ぶと「マージ済み」になる)。
#[derive(Debug)]
pub struct FieldTypeMap {
    bindings_only: HashMap<String, UnifiedType>,
    merged: HashMap<String, UnifiedType>,
}

impl FieldTypeMap {
    /// 両方の層を 1 回で組み立てる。
    ///
    /// `rust_decl_dict` が `None` (bindings.rs 無し) なら「bindings のみ」の層は
    /// 空になる。
    pub fn build(
        rust_decl_dict: Option<&RustDeclDict>,
        fields_dict: &FieldsDict,
        interner: &StringInterner,
    ) -> Self {
        let bindings_only = build_bindings_layer(rust_decl_dict);
        let merged = merge_fields_dict(&bindings_only, fields_dict, interner);
        Self { bindings_only, merged }
    }

    /// 「bindings のみ」の層を引く。
    pub(crate) fn get_bindings_only(&self, field_name: &str) -> Option<&UnifiedType> {
        self.bindings_only.get(field_name)
    }

    /// 「マージ済み」の層を引く。
    pub(crate) fn get_merged(&self, field_name: &str) -> Option<&UnifiedType> {
        self.merged.get(field_name)
    }
}

/// bindings.rs 由来の層を組み立てる。
///
/// 全 struct で同名フィールドの型が一致する場合のみ登録する。1 度でも型が
/// 割れた名前は `conflicts` に入り、以後は登録されない。したがって結果は
/// `dict.structs` (HashMap) の反復順に依らない。
fn build_bindings_layer(dict: Option<&RustDeclDict>) -> HashMap<String, UnifiedType> {
    let mut map: HashMap<String, UnifiedType> = HashMap::new();
    let mut conflicts: HashSet<String> = HashSet::new();
    if let Some(dict) = dict {
        for st in dict.structs.values() {
            for field in &st.fields {
                if conflicts.contains(&field.name) {
                    continue;
                }
                match map.entry(field.name.clone()) {
                    Entry::Vacant(e) => {
                        e.insert(field.uty.clone());
                    }
                    Entry::Occupied(e) => {
                        if e.get() != &field.uty {
                            conflicts.insert(field.name.clone());
                            e.remove();
                        }
                    }
                }
            }
        }
        // bitfield アクセサ getter の戻り値型を統合。
        // C ソースの `(*o).op_type` （Member 式）は意味的に「op_type フィールド」
        // 相当だが、bindings.rs では bitfield アクセサ getter (`pub fn op_type(&self) -> U16`)
        // として現れる。型推論では同名のフィールドアクセスと同じ扱いで OK。
        for ((_struct, method), ret_ty) in &dict.bitfield_method_types {
            if conflicts.contains(method) {
                continue;
            }
            let uty = UnifiedType::from_rust_str(ret_ty);
            match map.entry(method.clone()) {
                Entry::Vacant(e) => {
                    e.insert(uty);
                }
                Entry::Occupied(e) => {
                    if e.get() != &uty {
                        conflicts.insert(method.clone());
                        e.remove();
                    }
                }
            }
        }
    }
    map
}

/// 「bindings のみ」の層に `FieldsDict` の struct メンバーを足した層を作る。
///
/// bindings.rs に無い自動生成 struct (`body_details` 等) のフィールド型を、
/// Member 式の型推論で使えるようにするためのもの。bindings 側で既に登録
/// されている名前は bindings を優先する。
///
/// 同名フィールドが複数の struct にあるときは「先に見た struct の型」が残る
/// (先勝ち)。`iter_struct_defs()` は HashMap の反復で順序が実行ごとに変わる
/// ため、struct 名の文字列順に並べてから回す。こうしないと生成物が実行ごとに
/// 揺れる (例: `flags` が am_table の U8 になるか clone_params の UV になるか)。
/// 経緯と「型が割れる名前は登録しない」案との比較は
/// doc/plan/macrogen-performance-plan.md の Step 0。
fn merge_fields_dict(
    bindings_only: &HashMap<String, UnifiedType>,
    fields_dict: &FieldsDict,
    interner: &StringInterner,
) -> HashMap<String, UnifiedType> {
    let mut merged = bindings_only.clone();
    let mut defs: Vec<_> = fields_dict.iter_struct_defs().collect();
    defs.sort_by(|a, b| interner.get(*a.0).cmp(interner.get(*b.0)));
    for (_name, def) in defs {
        for m in &def.members {
            let member_name = interner.get(m.name);
            if merged.contains_key(member_name) {
                continue;
            }
            // 既存の負債: TypeRepr → Rust 型文字列 → UnifiedType の往復。
            // TypeRepr から UnifiedType を構造のまま作る変換器がまだ無いため
            // 文字列を経由している (CLAUDE.md「型の検査・操作は構造ベースで」)。
            // ここは生成物を変えない移設なので、往復ごと持ってきている。
            let rust_ty = m.type_repr.to_rust_string(interner);
            merged.insert(member_name.to_string(), UnifiedType::from_rust_str(&rust_ty));
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::Parser;
    use crate::preprocessor::{PPConfig, Preprocessor};
    use crate::rust_decl::{RustField, RustStruct};
    use std::io::Write;
    use std::ops::ControlFlow;
    use tempfile::NamedTempFile;

    /// C ソースをパースして `FieldsDict` を作る (全宣言を対象扱いにする)。
    fn fields_dict_from_c(code: &str) -> (FieldsDict, Preprocessor) {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(code.as_bytes()).unwrap();

        let mut pp = Preprocessor::new(PPConfig::default());
        pp.add_source_file(file.path()).unwrap();

        let mut dict = FieldsDict::new();
        {
            let mut parser = Parser::new(&mut pp).unwrap();
            parser
                .parse_each(|decl, _loc, _path, interner| {
                    dict.collect_from_external_decl(decl, true, interner);
                    ControlFlow::Continue(())
                })
                .unwrap();
        }
        (dict, pp)
    }

    fn rust_struct(name: &str, fields: &[(&str, &str)]) -> RustStruct {
        RustStruct {
            name: name.to_string(),
            fields: fields
                .iter()
                .map(|(fname, ty)| RustField {
                    name: fname.to_string(),
                    ty: ty.to_string(),
                    uty: UnifiedType::from_rust_str(ty),
                })
                .collect(),
        }
    }

    fn decl_dict(structs: &[RustStruct]) -> RustDeclDict {
        let mut dict = RustDeclDict::new();
        for st in structs {
            dict.structs.insert(st.name.clone(), st.clone());
        }
        dict
    }

    fn ty(s: &str) -> UnifiedType {
        UnifiedType::from_rust_str(s)
    }

    /// bindings の層: 全 struct で型が一致する名前だけが残る。
    /// 3 つ目の struct が最初の型と一致していても、1 度割れた名前は戻らない。
    #[test]
    fn bindings_layer_drops_names_whose_types_disagree() {
        let structs = [
            rust_struct("a", &[("same", "U32"), ("split", "U8"), ("only_a", "*mut SV")]),
            rust_struct("b", &[("same", "U32"), ("split", "UV")]),
            rust_struct("c", &[("same", "U32"), ("split", "U8")]),
        ];
        // HashMap の反復順に依らないことを、辞書を作り直しながら確かめる
        for _ in 0..32 {
            let dict = decl_dict(&structs);
            let map = FieldTypeMap::build(Some(&dict), &FieldsDict::new(), &StringInterner::new());
            assert_eq!(map.get_bindings_only("same"), Some(&ty("U32")));
            assert_eq!(map.get_bindings_only("only_a"), Some(&ty("*mut SV")));
            assert_eq!(map.get_bindings_only("split"), None);
            assert_eq!(map.get_bindings_only("no_such_field"), None);
            // FieldsDict が空なら 2 つの層は同じ
            assert_eq!(map.get_merged("same"), Some(&ty("U32")));
            assert_eq!(map.get_merged("only_a"), Some(&ty("*mut SV")));
            assert_eq!(map.get_merged("split"), None);
        }
    }

    /// bitfield getter はフィールドと同じ扱いで登録され、型が割れれば外れる。
    #[test]
    fn bindings_layer_includes_bitfield_getters() {
        let mut dict = decl_dict(&[rust_struct("op", &[("op_flags", "U8"), ("op_next", "*mut OP")])]);
        let getters = [
            ("op", "op_type", "U16"),
            ("unop", "op_type", "U16"),
            // フィールド op_flags (U8) と型が違う getter → op_flags ごと外れる
            ("logop", "op_flags", "U16"),
            // getter 同士で型が割れる
            ("op", "op_private", "U8"),
            ("unop", "op_private", "U16"),
        ];
        for (st, method, ret) in getters {
            dict.bitfield_method_types
                .insert((st.to_string(), method.to_string()), ret.to_string());
        }
        let map = FieldTypeMap::build(Some(&dict), &FieldsDict::new(), &StringInterner::new());
        assert_eq!(map.get_bindings_only("op_type"), Some(&ty("U16")));
        assert_eq!(map.get_bindings_only("op_next"), Some(&ty("*mut OP")));
        assert_eq!(map.get_bindings_only("op_flags"), None);
        assert_eq!(map.get_bindings_only("op_private"), None);
    }

    /// bindings.rs が無ければ「bindings のみ」の層は空で、マージ済みの層は
    /// FieldsDict だけから決まる。
    #[test]
    fn without_bindings_only_fields_dict_fills_the_merged_layer() {
        let (fields_dict, pp) = fields_dict_from_c(
            "typedef unsigned char U8;\n\
             struct body { U8 type; };\n",
        );
        let map = FieldTypeMap::build(None, &fields_dict, pp.interner());
        assert_eq!(map.get_bindings_only("type"), None);
        assert_eq!(map.get_merged("type"), Some(&ty("U8")));
    }

    /// マージ済みの層: bindings に無い名前は struct 名順で最初の型 (先勝ち)、
    /// bindings にある名前は bindings の型のまま。
    #[test]
    fn merged_layer_takes_first_struct_by_name_and_keeps_bindings() {
        // `flags` は struct 名順で先頭の am_table (U8) が勝つ。宣言順は逆にして、
        // 宣言順 (= intern 順) で決まっていないことも確かめる。
        let code = "typedef unsigned char U8;\n\
                    typedef unsigned long UV;\n\
                    typedef long IV;\n\
                    struct zz_last { IV flags; IV both; };\n\
                    struct clone_params { UV flags; UV only_c; };\n\
                    struct am_table_short { U8 flags; };\n\
                    struct am_table { U8 flags; IV both; };\n";
        // bindings 側: `both` は一致して登録済み、`flags` は型が割れて未登録
        let structs = [
            rust_struct("x", &[("both", "*mut SV"), ("flags", "U32")]),
            rust_struct("y", &[("both", "*mut SV"), ("flags", "U16")]),
        ];
        // HashMap の反復順に依らないことを、辞書を作り直しながら確かめる
        for _ in 0..16 {
            let (fields_dict, pp) = fields_dict_from_c(code);
            let dict = decl_dict(&structs);
            let map = FieldTypeMap::build(Some(&dict), &fields_dict, pp.interner());

            // bindings のみの層は FieldsDict の影響を受けない
            assert_eq!(map.get_bindings_only("both"), Some(&ty("*mut SV")));
            assert_eq!(map.get_bindings_only("flags"), None);
            assert_eq!(map.get_bindings_only("only_c"), None);

            // bindings で割れて外れた名前は、FieldsDict の先頭 struct の型で埋まる
            assert_eq!(map.get_merged("flags"), Some(&ty("U8")));
            // bindings にある名前は上書きされない
            assert_eq!(map.get_merged("both"), Some(&ty("*mut SV")));
            // FieldsDict にしか無い名前
            assert_eq!(map.get_merged("only_c"), Some(&ty("UV")));
            assert_eq!(map.get_merged("no_such_field"), None);
        }
    }
}
