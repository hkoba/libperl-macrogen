//! マクロ型推論エンジン
//!
//! マクロ定義から型情報を推論するためのモジュール。
//! ExprId を活用し、複数ソースからの型制約を収集・管理する。

use std::collections::{HashMap, HashSet};

use crate::apidoc::ApidocDict;
use crate::apidoc_patches::ApidocPatchSet;
use crate::ast::{AssertKind, BlockItem, Expr, ExprKind};
use crate::c_fn_decl::CFnDeclDict;
use crate::fields_dict::FieldsDict;
use crate::inline_fn::InlineFnDict;
use crate::intern::{InternedStr, StringInterner};
use crate::macro_def::{MacroDef, MacroKind, MacroTable};
use crate::parser::{
    parse_expression_from_tokens_ref_with_stats,
    parse_expression_from_tokens_ref_with_generic_params,
    parse_statement_from_tokens_ref_with_stats,
    parse_statement_from_tokens_ref_with_generic_params,
    parse_block_items_from_tokens_ref_with_stats,
    parse_block_items_from_tokens_ref_with_generic_params,
    ParseStats,
};
use crate::rust_decl::RustDeclDict;
use crate::semantic::SemanticAnalyzer;
use crate::preprocessor::Preprocessor;
use crate::source::FileRegistry;
use crate::token::{Token, TokenKind};
use crate::type_env::{TypeConstraint, TypeEnv};
use crate::type_repr::TypeRepr;

// use std::io;
// use crate::SexpPrinter;

/// 展開を抑制するマクロシンボル
///
/// これらのマクロは展開せずに AST に関数呼び出しとして残す。
/// パターン検出（SvANY）や特殊処理（assert）に使用。
#[derive(Debug, Clone, Copy)]
pub struct NoExpandSymbols {
    /// assert マクロ
    pub assert: InternedStr,
    /// assert_ マクロ（Perl 独自）
    pub assert_: InternedStr,
}

impl NoExpandSymbols {
    /// 新しい NoExpandSymbols を作成
    pub fn new(interner: &mut StringInterner) -> Self {
        Self {
            assert: interner.intern("assert"),
            assert_: interner.intern("assert_"),
        }
    }

    /// 全シンボルをイテレート
    pub fn iter(&self) -> impl Iterator<Item = InternedStr> {
        [self.assert, self.assert_].into_iter()
    }
}

/// 明示的に展開するマクロのシンボル
///
/// `preserve_function_macros` モードで展開対象となるマクロ。
/// これらは単純なフィールドアクセスや `__builtin_expect` ラッパーなので、
/// インライン展開した方が効率的。
#[derive(Debug, Clone, Copy)]
pub struct ExplicitExpandSymbols {
    /// SvANY マクロ（sv->sv_any に展開）
    pub sv_any: InternedStr,
    /// SvFLAGS マクロ（sv->sv_flags に展開）
    pub sv_flags: InternedStr,
    /// CvFLAGS マクロ（cv->sv_flags に展開、CV 用）
    pub cv_flags: InternedStr,
    /// HEK_FLAGS マクロ（hek->hek_flags に展開）
    pub hek_flags: InternedStr,
    /// EXPECT マクロ（__builtin_expect のラッパー）
    pub expect: InternedStr,
    /// LIKELY マクロ（__builtin_expect(cond, 1) のラッパー）
    pub likely: InternedStr,
    /// UNLIKELY マクロ（__builtin_expect(cond, 0) のラッパー）
    pub unlikely: InternedStr,
    /// cBOOL マクロ（条件を bool に変換）
    pub cbool: InternedStr,
    /// __ASSERT_ マクロ（DEBUGGING 時のアサーション）
    pub assert_underscore_: InternedStr,
    /// STR_WITH_LEN マクロ（文字列リテラルと長さのペア）
    pub str_with_len: InternedStr,
    /// ASSERT_IS_LITERAL マクロ（`("" x "")` の literal-only assert、
    /// 5.36+ の STR_WITH_LEN が使用。意味的には identity なので展開し、
    /// パーサの隣接文字列連結還元で `x` に潰す）
    pub assert_is_literal: InternedStr,
    /// INT2PTR マクロ（整数からポインタへのキャスト）
    pub int2ptr: InternedStr,
    /// assert_not_ROK マクロ（assert_ ラッパー）
    pub assert_not_rok: InternedStr,
    /// assert_not_glob マクロ（assert_ ラッパー）
    pub assert_not_glob: InternedStr,
    /// MUTABLE_PTR マクロ（identity キャスト）
    pub mutable_ptr: InternedStr,
}

impl ExplicitExpandSymbols {
    /// 新しい ExplicitExpandSymbols を作成
    pub fn new(interner: &mut StringInterner) -> Self {
        Self {
            sv_any: interner.intern("SvANY"),
            sv_flags: interner.intern("SvFLAGS"),
            cv_flags: interner.intern("CvFLAGS"),
            hek_flags: interner.intern("HEK_FLAGS"),
            expect: interner.intern("EXPECT"),
            likely: interner.intern("LIKELY"),
            unlikely: interner.intern("UNLIKELY"),
            cbool: interner.intern("cBOOL"),
            assert_underscore_: interner.intern("__ASSERT_"),
            str_with_len: interner.intern("STR_WITH_LEN"),
            assert_is_literal: interner.intern("ASSERT_IS_LITERAL"),
            int2ptr: interner.intern("INT2PTR"),
            assert_not_rok: interner.intern("assert_not_ROK"),
            assert_not_glob: interner.intern("assert_not_glob"),
            mutable_ptr: interner.intern("MUTABLE_PTR"),
        }
    }

    /// 全シンボルをイテレート
    ///
    /// 注: `mutable_ptr` は含めない。MUTABLE_PTR をインライン展開すると
    /// `MUTABLE_SV(p)` 等の本体が `((SV*)({void*p_=(p);p_;}))` になり、
    /// identity StmtExpr 越しに外側キャストがパラメータへ逆伝播して
    /// `p: *mut SV` に狭まる (SAVECOMPPAD 等の呼び出し側で型不一致)。
    /// 呼び出しとして保存すれば `MUTABLE_PTR(p: *mut c_void)` の引数制約から
    /// `p: *mut c_void` が正しく付き、呼び出し側は cast_arg_syn_if_needed が
    /// `as *mut c_void` を挿す。
    pub fn iter(&self) -> impl Iterator<Item = InternedStr> {
        [
            self.sv_any,
            self.sv_flags,
            self.cv_flags,
            self.hek_flags,
            self.expect,
            self.likely,
            self.unlikely,
            self.cbool,
            self.assert_underscore_,
            self.str_with_len,
            self.assert_is_literal,
            self.int2ptr,
            self.assert_not_rok,
            self.assert_not_glob,
        ].into_iter()
    }
}

/// マクロのパース結果
#[derive(Debug, Clone)]
pub enum ParseResult {
    /// 式としてパース成功
    Expression(Box<Expr>),
    /// 文としてパース成功
    Statement(Vec<BlockItem>),
    /// パース不能（エラーメッセージ付き）
    Unparseable(Option<String>),
}

// ============================================================================
// MacroAst: マクロの AST 表現（パラメータ情報付き）
// ============================================================================

/// マクロパラメータの AST 表現
///
/// 各パラメータは `Expr` として表現され、固有の `ExprId` を持つ。
/// これにより、パラメータの型制約も `expr_constraints` に統一的に格納できる。
#[derive(Debug, Clone)]
pub struct MacroParam {
    /// パラメータ名
    pub name: InternedStr,
    /// パラメータを表す Expr（ExprKind::Ident を持つ）
    pub expr: Expr,
}

impl MacroParam {
    /// 新しい MacroParam を作成
    pub fn new(name: InternedStr, loc: crate::source::SourceLocation) -> Self {
        Self {
            name,
            expr: Expr::new(ExprKind::Ident(name), loc),
        }
    }

    /// パラメータの ExprId を取得
    pub fn expr_id(&self) -> crate::ast::ExprId {
        self.expr.id
    }
}

/// 推論状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InferStatus {
    /// 未処理
    Pending,
    /// 全ての型が確定
    TypeComplete,
    /// 一部の型が未確定
    TypeIncomplete,
    /// 型推論不能
    TypeUnknown,
}

impl Default for InferStatus {
    fn default() -> Self {
        Self::Pending
    }
}

/// apidoc からリテラル文字列パラメータを収集
///
/// `"..."` 形式の引数を持つパラメータを記録する。
fn collect_literal_string_params(entry: &crate::apidoc::ApidocEntry, info: &mut MacroInferInfo) {
    use crate::apidoc::ApidocEntry;

    for (i, arg) in entry.args.iter().enumerate() {
        if ApidocEntry::is_literal_string_keyword(&arg.ty) {
            info.literal_string_params.insert(i);
        }
    }
}

/// apidoc からジェネリック型パラメータを収集
///
/// `type` や `cast` キーワードを持つパラメータをジェネリック型として扱う。
fn collect_generic_params(entry: &crate::apidoc::ApidocEntry, info: &mut MacroInferInfo) {
    use crate::apidoc::ApidocEntry;

    const PARAM_NAMES: [char; 7] = ['T', 'U', 'V', 'W', 'X', 'Y', 'Z'];
    let mut param_idx = 0;

    // パラメータの type/cast を収集
    for (i, arg) in entry.args.iter().enumerate() {
        if ApidocEntry::is_type_param_keyword(&arg.ty) {
            if param_idx < PARAM_NAMES.len() {
                let name = PARAM_NAMES[param_idx].to_string();
                info.generic_type_params.insert(i as i32, name);
                param_idx += 1;
            }
        }
    }

    // 戻り値型の type/cast を収集
    if entry.returns_type_param() {
        // 最初のパラメータの type と同じ場合は同じ名前を使う
        // （NUM2PTR のように戻り値型とパラメータの type が同じ場合）
        let name = if let Some(first_name) = info.generic_type_params.get(&0) {
            first_name.clone()
        } else if param_idx < PARAM_NAMES.len() {
            PARAM_NAMES[param_idx].to_string()
        } else {
            "T".to_string()
        };
        info.generic_type_params.insert(-1, name); // -1 = return type
    }
}

/// マクロの型推論情報
#[derive(Debug, Clone)]
pub struct MacroInferInfo {
    /// マクロ名
    pub name: InternedStr,
    /// ターゲットマクロかどうか
    pub is_target: bool,
    /// マクロ本体にトークンがあるかどうか
    pub has_body: bool,
    /// 関数形式マクロかどうか
    pub is_function: bool,

    /// このマクロが使用する他のマクロ（def-use 関係）
    pub uses: HashSet<InternedStr>,
    /// このマクロを使用するマクロ（use-def 関係）
    pub used_by: HashSet<InternedStr>,

    /// THX 依存（aTHX, tTHX, my_perl を含む）
    pub is_thx_dependent: bool,

    /// トークン連結 (##) を含む（推移的）
    pub has_token_pasting: bool,

    /// パラメータリスト（各パラメータは ExprId を持つ）
    pub params: Vec<MacroParam>,

    /// パース結果
    pub parse_result: ParseResult,

    /// 型環境（収集された型制約）
    pub type_env: TypeEnv,

    /// 引数の型推論状態
    pub args_infer_status: InferStatus,

    /// 戻り値の型推論状態
    pub return_infer_status: InferStatus,

    /// ジェネリック型パラメータ情報
    ///
    /// apidoc で `type` や `cast` として宣言されたパラメータは、
    /// Rust のジェネリック型パラメータとして扱う。
    /// key: パラメータインデックス（-1 は戻り値型）
    /// value: 型パラメータ名 ("T", "U", etc.)
    pub generic_type_params: HashMap<i32, String>,

    /// リテラル文字列パラメータのインデックス集合
    ///
    /// apidoc で `"..."` 形式の引数として宣言されたパラメータ。
    /// Rust では `&str` 型として出力する。
    pub literal_string_params: HashSet<usize>,

    /// 関数呼び出しの数（パース時に検出）
    pub function_call_count: usize,
    /// ポインタデリファレンスの数（パース時に検出）
    pub deref_count: usize,

    /// 呼び出される関数名の集合（マクロ以外の関数呼び出し）
    pub called_functions: HashSet<InternedStr>,
    /// 利用不可関数の呼び出しを含む（直接または推移的）
    pub calls_unavailable: bool,
    /// apidoc patches / skip-list で skip_codegen 指定された対象自身か
    ///
    /// 直接の skip 対象にしか立てない。伝播では `is_unavailable_for_codegen()`
    /// で `calls_unavailable` と OR を取って参照する。
    pub apidoc_suppressed: bool,
    /// apidoc 戻り値型が `pair` (カンマ式で複数値を返す) のマクロか。
    /// 単一の戻り値を持つ Rust 関数に落とせないため codegen 対象外にする
    /// (STR_WITH_LEN 等。doc/plan/skip-pair-return-type-macros.md Step 1)。
    pub pair_return: bool,
    /// 本体が書き込む (代入・複合代入・増減) かアドレスを取る仮引数 (GH #27)。
    ///
    /// C マクロの仮引数はテキスト置換なので、これらは呼び出し側の左辺値
    /// そのものを指す out-parameter (`MgPV_const(mg, lp)` の `lp`、
    /// `SAVECLEARSV(sv)` の `&sv`)。Rust fn の by-value 引数に落とすと
    /// 書き戻しが消える (あるいは局所コピーのアドレスが外へ漏れる) ため、
    /// 非空のマクロは fn を生成しない。`pair_return` と同じく used_by 伝播には
    /// 乗せず、AST 呼び出しが残った caller だけを called_functions 検査で降格する。
    pub lvalue_params: Vec<InternedStr>,

    // ── Phase 2 確定型（resolve_param_and_return_types で設定）──

    /// パラメータの確定型（Rust 型文字列）
    pub resolved_param_types: Vec<String>,

    /// 戻り値の確定型（Rust 型文字列）
    pub resolved_return_type: Option<String>,

    /// ポインタパラメータの const 位置集合
    pub const_pointer_positions: HashSet<usize>,

    /// bool を返すマクロか（依存順解析で確定）
    pub is_bool_return: bool,

    /// Statement 本体が Rust fn として表現できない要素を含む:
    /// ローカル宣言 (BlockItem::Decl — fn 内に落としても無意味) や、
    /// typedef 名を値として使う式 (dTHXa 等の宣言マクロの誤パース跡)。
    /// これが立っている場合は Statement 確定 (= fn 生成) を行わない。
    pub stmt_unrepresentable: bool,

    /// Phase 2 の名前使用解析 (mut 必要性 / 未使用 / 代入前 AddrOf)。
    /// analyze_all_macros で設定し、Phase 3 は読むだけ (GH #16/#22/#23)
    pub local_usage: Option<crate::local_usage::LocalUsageAnalysis>,
}

impl MacroInferInfo {
    /// 新しい MacroInferInfo を作成
    pub fn new(name: InternedStr) -> Self {
        Self {
            name,
            is_target: false,
            has_body: false,
            is_function: false,
            uses: HashSet::new(),
            used_by: HashSet::new(),
            is_thx_dependent: false,
            has_token_pasting: false,
            params: Vec::new(),
            parse_result: ParseResult::Unparseable(None),
            type_env: TypeEnv::new(),
            args_infer_status: InferStatus::Pending,
            return_infer_status: InferStatus::Pending,
            generic_type_params: HashMap::new(),
            literal_string_params: HashSet::new(),
            function_call_count: 0,
            deref_count: 0,
            called_functions: HashSet::new(),
            calls_unavailable: false,
            apidoc_suppressed: false,
            pair_return: false,
            lvalue_params: Vec::new(),
            resolved_param_types: Vec::new(),
            resolved_return_type: None,
            const_pointer_positions: HashSet::new(),
            is_bool_return: false,
            stmt_unrepresentable: false,
            local_usage: None,
        }
    }

    /// unsafe 操作を含むか
    pub fn has_unsafe_ops(&self) -> bool {
        self.function_call_count > 0 || self.deref_count > 0
    }

    /// 出力可否の総合判定
    ///
    /// `calls_unavailable`（不在関数を呼ぶ／推移的）または
    /// `apidoc_suppressed`（自分が skip_codegen 対象）のいずれかが立っていれば
    /// codegen 対象外。propagation や cascade 検査ではこのヘルパーを使う。
    ///
    /// 注意: `pair_return` はここに **含めない**。pair マクロは caller 側で
    /// トークン展開されて消えるのが通常で (newSVpvs → STR_WITH_LEN 等)、
    /// used_by (= `uses`) 経由の伝播に乗せると展開済みの caller まで
    /// 巻き添えになる。fn 生成の抑止は Phase 3 の pair_return 分岐、
    /// AST 呼び出しが残った caller の降格は check_function_availability の
    /// called_functions 検査が担う。
    pub fn is_unavailable_for_codegen(&self) -> bool {
        self.calls_unavailable || self.apidoc_suppressed
    }

    /// by-value 引数の Rust fn として表現できないマクロか
    ///
    /// `pair_return` (カンマ式で複数値) または `lvalue_params` 非空
    /// (仮引数が out-parameter)。どちらも fn 自体を生成せず、呼び出しが
    /// AST に残った caller を called_functions 検査で降格する。
    pub fn is_not_expressible_as_fn(&self) -> bool {
        self.pair_return || !self.lvalue_params.is_empty()
    }

    /// パラメータ名から対応する ExprId を検索
    pub fn find_param_expr_id(&self, name: InternedStr) -> Option<crate::ast::ExprId> {
        self.params.iter()
            .find(|p| p.name == name)
            .map(|p| p.expr_id())
    }

    /// 引数と戻り値の両方が確定しているか
    pub fn is_fully_confirmed(&self) -> bool {
        self.args_infer_status == InferStatus::TypeComplete
            && self.return_infer_status == InferStatus::TypeComplete
    }

    /// 使用するマクロを追加
    pub fn add_use(&mut self, used_macro: InternedStr) {
        self.uses.insert(used_macro);
    }

    /// 使用されるマクロを追加
    pub fn add_used_by(&mut self, user_macro: InternedStr) {
        self.used_by.insert(user_macro);
    }

    /// パース結果が式かどうか
    pub fn is_expression(&self) -> bool {
        matches!(self.parse_result, ParseResult::Expression(_))
    }

    /// パース結果が文かどうか
    pub fn is_statement(&self) -> bool {
        matches!(self.parse_result, ParseResult::Statement(_))
    }

    /// パース可能かどうか
    pub fn is_parseable(&self) -> bool {
        !matches!(self.parse_result, ParseResult::Unparseable(_))
    }

    /// マクロの戻り値型を取得
    ///
    /// 1. return_constraints があればそれを使用
    /// 2. 式マクロの場合、ルート式の型制約を使用
    pub fn get_return_type(&self) -> Option<&crate::type_repr::TypeRepr> {
        // return_constraints とルート式制約の両方から、
        // Tier ベースで最高確度の制約を選択
        let mut best: Option<(&crate::type_repr::TypeRepr, u8)> = None;

        // return_constraints (apidoc 由来等)
        for c in &self.type_env.return_constraints {
            let tier = c.ty.confidence_tier();
            if best.is_none() || tier < best.unwrap().1 {
                best = Some((&c.ty, tier));
            }
        }

        // 式マクロの場合、ルート式の制約も候補に
        if let ParseResult::Expression(ref expr) = self.parse_result {
            if let Some(constraints) = self.type_env.get_expr_constraints(expr.id) {
                for c in constraints {
                    let tier = c.ty.confidence_tier();
                    if best.is_none() || tier < best.unwrap().1 {
                        best = Some((&c.ty, tier));
                    }
                }
            }
        }

        best.map(|(ty, _)| ty)
    }

    /// 複数文マクロで、全パラメータに型制約が集まっているか。
    ///
    /// Statement マクロの戻り値は定義上 `()` なので、ルート式の型制約
    /// (Expression マクロの確定根拠) は存在しない。代わりに「引数側の
    /// 制約が揃っていること」を確定条件にする (PAD_SET_CUR_NOSAVE 等)。
    /// 制約の無いパラメータが残るものは従来どおり未確定に落とし、
    /// `/* unknown */` 型のまま fn を emit してしまう事故を防ぐ。
    pub fn is_statement_with_resolvable_params(&self) -> bool {
        !self.stmt_unrepresentable
            && matches!(self.parse_result, ParseResult::Statement(_))
            && self.params.iter().all(|p| {
                self.type_env.param_constraints.contains_key(&p.name)
                    || self
                        .type_env
                        .param_to_exprs
                        .get(&p.name)
                        .is_some_and(|ids| {
                            ids.iter()
                                .any(|id| self.type_env.expr_constraints.contains_key(id))
                        })
            })
    }
}

/// マクロ型推論コンテキスト
///
/// 全マクロの型推論を管理する。
pub struct MacroInferContext {
    /// マクロ名 → 推論情報
    pub macros: HashMap<InternedStr, MacroInferInfo>,

    /// 型確定済みマクロ
    pub confirmed: HashSet<InternedStr>,

    /// 型未確定マクロ
    pub unconfirmed: HashSet<InternedStr>,

    /// 型推論不能マクロ
    pub unknown: HashSet<InternedStr>,

    /// デバッグ対象マクロ名（文字列）
    pub debug_macros: HashSet<String>,

    /// 確定済みマクロのパラメータ型キャッシュ
    /// マクロ名 → [(パラメータ名, 型文字列)]
    /// ネストしたマクロ呼び出しからの型伝播に使用
    pub macro_param_types: HashMap<String, Vec<(String, String)>>,

    /// apidoc_patches の return_type_override が当たっている名前の集合。
    /// これらの apidoc 戻り値制約は手書き修正なので PatchOverride source
    /// (Tier 0) を与え、callee 伝播 (Tier 1) にも勝たせる (GH #15 AvFILL)
    pub return_override_names: HashSet<InternedStr>,
}

impl MacroInferContext {
    /// 新しいコンテキストを作成
    pub fn new() -> Self {
        Self {
            macros: HashMap::new(),
            confirmed: HashSet::new(),
            unconfirmed: HashSet::new(),
            unknown: HashSet::new(),
            debug_macros: HashSet::new(),
            macro_param_types: HashMap::new(),
            return_override_names: HashSet::new(),
        }
    }

    /// デバッグ対象マクロを設定
    pub fn set_debug_macros(&mut self, macros: impl IntoIterator<Item = String>) {
        self.debug_macros = macros.into_iter().collect();
    }

    /// マクロがデバッグ対象かどうか
    pub fn is_debug_target(&self, name: &str) -> bool {
        self.debug_macros.contains(name)
    }

    /// マクロ情報を登録
    pub fn register(&mut self, info: MacroInferInfo) {
        let name = info.name;
        self.macros.insert(name, info);
    }

    /// マクロ情報を取得
    pub fn get(&self, name: InternedStr) -> Option<&MacroInferInfo> {
        self.macros.get(&name)
    }

    /// マクロ情報を可変で取得
    pub fn get_mut(&mut self, name: InternedStr) -> Option<&mut MacroInferInfo> {
        self.macros.get_mut(&name)
    }

    /// apidoc skip_codegen を `apidoc_suppressed` フラグに反映
    ///
    /// `patches.skip_codegen` の各エントリ名を interner で解決し、
    /// 該当するマクロが見つかれば `info.apidoc_suppressed = true` を立てる。
    /// マッチしたマクロ数を返す（インライン関数側のマッチは
    /// `InlineFnDict::apply_apidoc_suppressions` が別途扱う）。
    pub fn apply_apidoc_suppressions(
        &mut self,
        patches: &ApidocPatchSet,
        interner: &StringInterner,
    ) -> usize {
        let mut count = 0usize;
        for name_str in patches.skip_codegen.keys() {
            if let Some(interned) = interner.lookup(name_str) {
                if let Some(info) = self.macros.get_mut(&interned) {
                    info.apidoc_suppressed = true;
                    count += 1;
                }
            }
        }
        count
    }

    /// def-use 関係を構築
    ///
    /// 各マクロの uses 情報から used_by を逆引きで構築する。
    pub fn build_use_relations(&mut self) {
        // まず uses 情報を収集
        let use_pairs: Vec<(InternedStr, InternedStr)> = self
            .macros
            .iter()
            .flat_map(|(user, info)| {
                info.uses
                    .iter()
                    .map(move |used| (*user, *used))
            })
            .collect();

        // used_by を設定
        for (user, used) in use_pairs {
            if let Some(used_info) = self.macros.get_mut(&used) {
                used_info.add_used_by(user);
            }
        }
    }

    /// 初期分類を行う
    ///
    /// 各マクロの状態に基づいて confirmed/unconfirmed/unknown に分類する。
    pub fn classify_initial(&mut self) {
        for (name, info) in &self.macros {
            if info.is_fully_confirmed() {
                self.confirmed.insert(*name);
            } else if info.args_infer_status == InferStatus::TypeUnknown
                || info.return_infer_status == InferStatus::TypeUnknown
            {
                self.unknown.insert(*name);
            } else {
                self.unconfirmed.insert(*name);
            }
        }
    }

    /// 推論候補を取得
    ///
    /// 未確定マクロのうち、使用するマクロが全て確定済みのものを返す。
    /// 使用マクロ数の少ない順にソート。
    pub fn get_inference_candidates(&self) -> Vec<InternedStr> {
        let mut candidates: Vec<_> = self
            .unconfirmed
            .iter()
            .filter(|name| {
                if let Some(info) = self.macros.get(name) {
                    // 使用するマクロが全て confirmed に含まれているか
                    info.uses.iter().all(|used| {
                        self.confirmed.contains(used) || !self.macros.contains_key(used)
                    })
                } else {
                    false
                }
            })
            .copied()
            .collect();

        // 使用マクロ数でソート。第2キーに InternedStr (intern 順) を使い、
        // HashSet 由来の順序揺れを排除する — 確定順が揺れると
        // param_types_cache の内容が変わり、生成コードが run ごとに揺れる。
        candidates.sort_by_key(|name| {
            (
                self.macros
                    .get(name)
                    .map(|info| info.uses.len())
                    .unwrap_or(0),
                *name,
            )
        });

        candidates
    }

    /// マクロを確定済みに移動
    pub fn mark_confirmed(&mut self, name: InternedStr) {
        self.unconfirmed.remove(&name);
        self.confirmed.insert(name);
        if let Some(info) = self.macros.get_mut(&name) {
            info.args_infer_status = InferStatus::TypeComplete;
            info.return_infer_status = InferStatus::TypeComplete;
        }
    }

    /// マクロのパラメータ型をキャッシュに保存
    ///
    /// ネストしたマクロ呼び出しからの型伝播に使用される。
    /// `mark_confirmed` の後に呼び出す。
    pub fn cache_param_types(&mut self, name: InternedStr, interner: &StringInterner) {
        let mut temp_cache = HashMap::new();
        self.cache_param_types_to(name, interner, &mut temp_cache);
        self.macro_param_types.extend(temp_cache);
    }

    /// パラメータ型を外部キャッシュに保存
    pub fn cache_param_types_to(
        &self,
        name: InternedStr,
        interner: &StringInterner,
        cache: &mut HashMap<String, Vec<(String, String)>>,
    ) {
        let info = match self.macros.get(&name) {
            Some(info) => info,
            None => return,
        };

        let macro_name = interner.get(name).to_string();
        let mut param_types = Vec::new();

        for param in &info.params {
            let param_name = interner.get(param.name).to_string();

            // パラメータの型を取得（param_to_exprs 経由）
            let type_str = if let Some(expr_ids) = info.type_env.param_to_exprs.get(&param.name) {
                // 非 void 制約のうち最も確度の高い (tier 最小) ものを使用。
                // 「最初に見つかったもの」だと symbol lookup (tier 4) が
                // apidoc/コールサイト由来 (tier ≤ 3) を覆い隠し、伝播先の
                // マクロが誤った型 (例: PADLIST 値渡し) を継承してしまう。
                let mut best: Option<(&crate::type_repr::TypeRepr, u8)> = None;
                for expr_id in expr_ids {
                    if let Some(constraints) = info.type_env.expr_constraints.get(expr_id) {
                        for c in constraints {
                            if c.ty.is_void() {
                                continue;
                            }
                            let tier = c.ty.confidence_tier();
                            if best.is_none() || tier < best.unwrap().1 {
                                best = Some((&c.ty, tier));
                            }
                        }
                    }
                }
                best.map(|(ty, _)| ty.to_rust_string(interner))
            } else {
                // フォールバック: param.expr の ExprId から取得
                let expr_id = param.expr_id();
                info.type_env.expr_constraints.get(&expr_id)
                    .and_then(|constraints| constraints.first())
                    .map(|c| c.ty.to_rust_string(interner))
            };

            if let Some(ty) = type_str {
                param_types.push((param_name, ty));
            }
        }

        if !param_types.is_empty() {
            cache.insert(macro_name, param_types);
        }
    }

    /// マクロのパラメータ型キャッシュを取得
    pub fn get_macro_param_types(&self) -> &HashMap<String, Vec<(String, String)>> {
        &self.macro_param_types
    }

    /// マクロを未知に移動（引数側）
    pub fn mark_args_unknown(&mut self, name: InternedStr) {
        if let Some(info) = self.macros.get_mut(&name) {
            info.args_infer_status = InferStatus::TypeUnknown;
        }
    }

    /// マクロを未知に移動（戻り値側）
    pub fn mark_return_unknown(&mut self, name: InternedStr) {
        if let Some(info) = self.macros.get_mut(&name) {
            info.return_infer_status = InferStatus::TypeUnknown;
        }
    }

    /// マクロを unknown 集合に移動
    pub fn move_to_unknown(&mut self, name: InternedStr) {
        self.unconfirmed.remove(&name);
        self.unknown.insert(name);
    }

    /// 統計情報を取得
    pub fn stats(&self) -> MacroInferStats {
        let mut args_unknown = 0;
        let mut return_unknown = 0;
        for info in self.macros.values() {
            if info.args_infer_status == InferStatus::TypeUnknown {
                args_unknown += 1;
            }
            if info.return_infer_status == InferStatus::TypeUnknown {
                return_unknown += 1;
            }
        }
        MacroInferStats {
            total: self.macros.len(),
            confirmed: self.confirmed.len(),
            unconfirmed: self.unconfirmed.len(),
            args_unknown,
            return_unknown,
        }
    }

    /// Phase 1: MacroInferInfo の初期構築（パースまで、型推論なし）
    ///
    /// 返り値: (info, has_pasting_direct, has_thx_direct)
    /// - has_pasting_direct: マクロ本体に直接 ## が含まれるか
    /// - has_thx_direct: マクロ本体に直接 aTHX/tTHX/my_perl が含まれるか
    pub fn build_macro_info(
        &self,
        def: &MacroDef,
        pp: &mut Preprocessor,
        typedefs: &HashSet<InternedStr>,
        thx_symbols: (InternedStr, InternedStr, InternedStr),
        no_expand: NoExpandSymbols,
        perl_build_mode: crate::perl_config::PerlBuildMode,
    ) -> (MacroInferInfo, bool, bool) {
        let mut info = MacroInferInfo::new(def.name);
        info.is_target = def.is_target;
        info.has_body = !def.body.is_empty();
        info.is_function = matches!(def.kind, MacroKind::Function { .. });

        // パラメータ名を取得
        let params: Vec<InternedStr> = if let MacroKind::Function { params, .. } = &def.kind {
            for &param_name in params {
                info.params.push(MacroParam::new(param_name, crate::source::SourceLocation::default()));
            }
            params.clone()
        } else {
            Vec::new()
        };

        // 直接 ## を含むかチェック
        let has_pasting_direct = def.body.iter().any(|t| matches!(t.kind, TokenKind::HashHash));

        // マクロ本体を展開（Preprocessor を使用）
        // no_expand マクロを skip_expand_macros に一時的に追加
        for sym in no_expand.iter() {
            pp.add_skip_expand_macro(sym);
        }

        let mut in_progress = HashSet::new();
        in_progress.insert(def.name); // 自己参照防止

        let (expanded_tokens, called_macros) = match pp.expand_macro_body_for_inference(
            &def.body,
            &params,
            &[], // 引数なし（マクロ定義の解析なので）
            &mut in_progress,
        ) {
            Ok(result) => result,
            Err(_) => {
                // 展開に失敗した場合は元のトークンを使用
                (def.body.clone(), HashSet::new())
            }
        };

        // _CANNOT を含むマクロは生成抑制（fakesdio.h/nostdio.h 由来）
        let has_cannot = expanded_tokens.iter().any(|t| {
            matches!(&t.kind, TokenKind::StringLit(s) if s == b"CANNOT")
        });
        if has_cannot {
            info.calls_unavailable = true;
            return (info, has_pasting_direct, false);
        }

        // assert_(cond) の後にカンマを注入（パースエラー防止）
        let expanded_tokens = inject_comma_after_assert_underscore(
            &expanded_tokens,
            &no_expand,
        );

        // def-use 関係を収集（呼び出されたマクロの集合から）
        self.collect_uses_from_called(&called_macros, &mut info);

        // THX 判定: 展開されたマクロに aTHX, tTHX が含まれるか、
        // または展開後トークンに my_perl が含まれるかをチェック。
        // 非 threaded perl では aTHX_ / pTHX_ が空展開され、my_perl も
        // 存在しないので、検出自体を短絡させて常に false にする。
        let (sym_athx, sym_tthx, sym_my_perl) = thx_symbols;
        let has_thx = if perl_build_mode.is_threaded() {
            let has_thx_from_uses = info.uses.contains(&sym_athx) || info.uses.contains(&sym_tthx);
            let has_my_perl = expanded_tokens.iter().any(|t| {
                matches!(t.kind, TokenKind::Ident(id) if id == sym_my_perl)
            });
            has_thx_from_uses || has_my_perl
        } else {
            false
        };

        // 初期値を設定（後で propagate で上書きされる可能性あり）
        info.has_token_pasting = has_pasting_direct;
        info.is_thx_dependent = has_thx;

        // パースを試行（pp から interner と files を取得）
        let interner = pp.interner();
        let files = pp.files();

        // 関数マクロの場合、全仮引数を generic_params として渡す
        let generic_params: HashMap<InternedStr, usize> = params.iter()
            .enumerate()
            .map(|(i, &name)| (name, i))
            .collect();

        let (parse_result, stats, detected_type_params) = self.try_parse_tokens(
            &expanded_tokens, interner, files, typedefs, generic_params,
        );
        info.parse_result = parse_result;

        // 本体が Rust fn として表現できないか判定:
        // - ローカル宣言 (fn 内に落ちても呼び出し側に届かず無意味)
        // - typedef 名を値として使う式 — `PerlInterpreter *my_perl = (a)` の
        //   ような宣言マクロ (dTHXa 等) が乗算/代入式に誤パースされた跡。
        //   Expression としてパースされた場合 (セミコロンなし) も同様。
        match &info.parse_result {
            ParseResult::Statement(items) => {
                info.stmt_unrepresentable = items.iter().any(|it| match it {
                    BlockItem::Decl(_) => true,
                    BlockItem::Stmt(crate::ast::Stmt::Expr(Some(e), _)) => {
                        Self::expr_uses_typedef_as_value(e, typedefs)
                    }
                    BlockItem::Stmt(_) => false,
                });
            }
            ParseResult::Expression(e) => {
                info.stmt_unrepresentable = Self::expr_uses_typedef_as_value(e, typedefs);
            }
            ParseResult::Unparseable(_) => {}
        }
        info.function_call_count = stats.function_call_count;
        info.deref_count = stats.deref_count;

        // 検出された型パラメータを generic_type_params にマッピング
        if !detected_type_params.is_empty() {
            let param_names = ['T', 'U', 'V', 'W', 'X', 'Y', 'Z'];
            let mut idx = 0;
            for (i, param) in params.iter().enumerate() {
                if detected_type_params.contains(param) && idx < param_names.len() {
                    info.generic_type_params.insert(i as i32, param_names[idx].to_string());
                    idx += 1;
                }
            }
        }

        // パース成功した場合、assert 呼び出しを Assert 式に変換
        match &mut info.parse_result {
            ParseResult::Expression(expr) => {
                convert_assert_calls(expr, interner);
            }
            ParseResult::Statement(items) => {
                for item in items {
                    if let BlockItem::Stmt(stmt) = item {
                        convert_assert_calls_in_stmt(stmt, interner);
                    }
                }
            }
            ParseResult::Unparseable(_) => {}
        }

        // パース成功した場合、関数呼び出しを収集
        match &info.parse_result {
            ParseResult::Expression(expr) => {
                Self::collect_function_calls_from_expr(expr, &mut info.called_functions);
            }
            ParseResult::Statement(block_items) => {
                Self::collect_function_calls_from_block_items(block_items, &mut info.called_functions);
            }
            ParseResult::Unparseable(_) => {}
        }

        (info, has_pasting_direct, has_thx)
    }

    /// Phase 2: 型推論の適用
    ///
    /// 既に登録済みの MacroInferInfo に対して型制約を収集する
    /// `return_types_cache` は確定済みマクロの戻り値型キャッシュ
    /// `param_types_cache` は確定済みマクロのパラメータ型キャッシュ
    pub fn infer_macro_types<'a>(
        &mut self,
        name: InternedStr,
        params: &[InternedStr],
        interner: &'a StringInterner,
        files: &'a FileRegistry,
        apidoc: Option<&'a ApidocDict>,
        fields_dict: Option<&'a FieldsDict>,
        rust_decl_dict: Option<&'a RustDeclDict>,
        inline_fn_dict: Option<&'a InlineFnDict>,
        typedefs: &'a HashSet<InternedStr>,
        return_types_cache: &HashMap<String, String>,
        param_types_cache: &HashMap<String, Vec<(String, String)>>,
    ) {
        let macro_name_str = interner.get(name);
        let is_debug = self.is_debug_target(macro_name_str);
        // self.macros の可変借用より前に読む (PatchOverride Tier 0 付与用)
        let is_return_override = self.return_override_names.contains(&name);

        if is_debug {
            eprintln!("\n[DEBUG infer_macro_types] macro={}", macro_name_str);
            eprintln!("  params: {:?}", params.iter().map(|p| interner.get(*p)).collect::<Vec<_>>());
        }

        let info = match self.macros.get_mut(&name) {
            Some(info) => info,
            None => return,
        };

        // パース成功した場合、型制約を収集
        if let ParseResult::Expression(ref expr) = info.parse_result {
            let mut analyzer = SemanticAnalyzer::with_rust_decl_dict(
                interner,
                apidoc,
                fields_dict,
                rust_decl_dict,
                inline_fn_dict,
            );

            // 確定済みマクロの戻り値型を設定（キャッシュへの参照を渡す）
            analyzer.set_macro_return_types(return_types_cache);

            // 確定済みマクロのパラメータ型を設定（ネストしたマクロ呼び出しからの型伝播用）
            analyzer.set_macro_param_types(param_types_cache);

            // apidoc 型情報付きでパラメータをシンボルテーブルに登録
            analyzer.register_macro_params_from_apidoc(name, params, files, typedefs);

            // 全式の型制約を収集
            analyzer.collect_expr_constraints(expr, &mut info.type_env);

            // デバッグ出力: 型制約の内容
            if is_debug {
                eprintln!("  [type_env after collect_expr_constraints]");
                for (expr_id, constraints) in &info.type_env.expr_constraints {
                    for c in constraints {
                        eprintln!("    expr_id={:?}: {} ({})", expr_id, c.ty.to_display_string(interner), c.context);
                    }
                }
                eprintln!("  [param_constraints]");
                for (param_id, constraints) in &info.type_env.param_constraints {
                    for c in constraints {
                        eprintln!("    param={}: {} ({})", interner.get(*param_id), c.ty.to_display_string(interner), c.context);
                    }
                }
                eprintln!("  [param_to_exprs]");
                for (param, expr_ids) in &info.type_env.param_to_exprs {
                    eprintln!("    param={}: {:?}", interner.get(*param), expr_ids);
                }
            }

            // マクロ自体の戻り値型を制約として追加
            if let Some(apidoc_dict) = apidoc {
                let macro_name_str = interner.get(name);
                if let Some(entry) = apidoc_dict.get(macro_name_str) {
                    if let Some(ref return_type) = entry.return_type {
                        let mut type_repr = TypeRepr::from_c_type_string(return_type, interner, files, typedefs);
                        // return_type_override 由来なら手書き修正として
                        // PatchOverride source (Tier 0) を与え、callee 伝播
                        // (Tier 1) にも勝たせる (GH #15 AvFILL)
                        if is_return_override {
                            if let TypeRepr::CType { ref mut source, .. } = type_repr {
                                *source = crate::type_repr::CTypeSource::PatchOverride {
                                    raw: return_type.clone(),
                                };
                            }
                        }
                        info.type_env.add_return_constraint(TypeConstraint::new(
                            expr.id,
                            type_repr,
                            format!("return type of macro {}", macro_name_str),
                        ));
                    }

                    // ジェネリック型パラメータを収集
                    collect_generic_params(entry, info);

                    // リテラル文字列パラメータを収集
                    collect_literal_string_params(entry, info);
                }
            }
        }

        // Statement の場合も型制約を収集
        if let ParseResult::Statement(ref block_items) = info.parse_result {
            let mut analyzer = SemanticAnalyzer::with_rust_decl_dict(
                interner,
                apidoc,
                fields_dict,
                rust_decl_dict,
                inline_fn_dict,
            );

            // 確定済みマクロの戻り値型を設定（キャッシュへの参照を渡す）
            analyzer.set_macro_return_types(return_types_cache);

            // 確定済みマクロのパラメータ型を設定（ネストしたマクロ呼び出しからの型伝播用）
            analyzer.set_macro_param_types(param_types_cache);

            // apidoc 型情報付きでパラメータをシンボルテーブルに登録
            analyzer.register_macro_params_from_apidoc(name, params, files, typedefs);

            // 各 BlockItem について型制約を収集
            for item in block_items {
                if let BlockItem::Stmt(stmt) = item {
                    analyzer.collect_stmt_constraints(stmt, &mut info.type_env);
                }
            }

            // デバッグ出力: 型制約の内容 (Expression 分岐と同等)
            if is_debug {
                eprintln!("  [type_env after collect_stmt_constraints]");
                // (自身の apidoc param 制約は後段で追加される)
                for (expr_id, constraints) in &info.type_env.expr_constraints {
                    for c in constraints {
                        eprintln!("    expr_id={:?}: {} ({})", expr_id, c.ty.to_display_string(interner), c.context);
                    }
                }
                eprintln!("  [param_constraints]");
                for (param_id, constraints) in &info.type_env.param_constraints {
                    for c in constraints {
                        eprintln!("    param={}: {} ({})", interner.get(*param_id), c.ty.to_display_string(interner), c.context);
                    }
                }
                eprintln!("  [param_to_exprs]");
                for (param, expr_ids) in &info.type_env.param_to_exprs {
                    eprintln!("    param={}: {:?}", interner.get(*param), expr_ids);
                }
            }
        }

        // マクロ自身の apidoc パラメータ宣言を Tier 3 の param 制約として登録。
        // symbol table 経由 (symbol lookup, Tier 4) だけだと、呼び出し先マクロの
        // apidoc 由来制約 (Tier 3) との競合に負ける (例: HvFILL の hv が
        // MUTABLE_HV の void* に引きずられて型消失する)。
        // apidoc の誤りは apidoc_patches (arg_type_override) 側で正す前提。
        if let Some(apidoc_dict) = apidoc {
            if let Some(entry) = apidoc_dict.get(macro_name_str) {
                if let Some(info) = self.macros.get_mut(&name) {
                    let decls: Vec<(InternedStr, crate::ast::ExprId, String)> = info
                        .params
                        .iter()
                        .enumerate()
                        .filter_map(|(i, mp)| {
                            entry
                                .args
                                .get(i)
                                .filter(|a| !a.ty.is_empty())
                                .map(|a| (mp.name, mp.expr_id(), a.ty.clone()))
                        })
                        .collect();
                    for (pname, expr_id, ty_str) in decls {
                        // from_apidoc_string の簡易パーサは "HV *const" (postfix
                        // const) 等を Void に潰すため、本パーサ経由で読み、
                        // 出所だけ Apidoc (Tier 3) に付け替える。
                        let mut tr =
                            TypeRepr::from_c_type_string(&ty_str, interner, files, typedefs);
                        if let TypeRepr::CType { source, .. } = &mut tr {
                            *source = crate::type_repr::CTypeSource::Apidoc {
                                raw: ty_str.clone(),
                            };
                        }
                        if tr.is_void() {
                            continue; // パース不能 (可変長引数 "..." 等) は登録しない
                        }
                        if is_debug {
                            eprintln!(
                                "  [apidoc param decl] {}: {:?} (from {:?})",
                                interner.get(pname), tr, ty_str
                            );
                        }
                        info.type_env.add_param_constraint(
                            pname,
                            TypeConstraint::new(
                                expr_id,
                                tr,
                                format!("apidoc param decl of {}", macro_name_str),
                            ),
                        );
                    }
                }
            }
        }
    }

    /// マクロの戻り値型を取得（キャッシュ更新用）
    pub fn get_macro_return_type(&self, name: InternedStr, interner: &StringInterner) -> Option<(String, String)> {
        self.macros.get(&name).and_then(|info| {
            info.get_return_type().map(|ty| {
                (interner.get(name).to_string(), ty.to_rust_string(interner))
            })
        })
    }

    /// トークン列から使用するマクロ/関数を収集
    /// 呼び出されたマクロを uses に追加
    ///
    /// TokenExpander が呼び出したマクロの集合（no_expand を含む）から、自分自身を除いて uses に追加する。
    fn collect_uses_from_called(
        &self,
        called_macros: &HashSet<InternedStr>,
        info: &mut MacroInferInfo,
    ) {
        for &id in called_macros {
            if id != info.name {
                info.add_use(id);
            }
        }
    }

    /// トークン列のトップレベル（括弧の外側）にセミコロンがあるか判定
    fn has_toplevel_semicolon(tokens: &[Token]) -> bool {
        let mut depth = 0;
        for t in tokens {
            match t.kind {
                TokenKind::LParen | TokenKind::LBrace | TokenKind::LBracket => depth += 1,
                TokenKind::RParen | TokenKind::RBrace | TokenKind::RBracket => {
                    if depth > 0 { depth -= 1; }
                }
                TokenKind::Semi if depth == 0 => return true,
                _ => {}
            }
        }
        false
    }

    /// 複数文パース結果から空文 (`;` 単体 = Stmt::Expr(None)) を除く。
    /// 空定義マクロ (非 DEBUGGING の DEBUG_Xv 等) の呼び出しを
    /// preprocessor が消した跡に残るセミコロン対策。
    fn strip_empty_stmts(items: Vec<BlockItem>) -> Vec<BlockItem> {
        use crate::ast::Stmt;
        items
            .into_iter()
            .filter(|it| !matches!(it, BlockItem::Stmt(Stmt::Expr(None, _))))
            .collect()
    }

    /// トークン列を式または文としてパース試行
    ///
    /// # Returns
    /// (パース結果, 関数呼び出しを含むか)
    fn try_parse_tokens(
        &self,
        tokens: &[crate::token::Token],
        interner: &StringInterner,
        files: &FileRegistry,
        typedefs: &HashSet<InternedStr>,
        generic_params: HashMap<InternedStr, usize>,
    ) -> (ParseResult, ParseStats, HashSet<InternedStr>) {
        if tokens.is_empty() {
            return (ParseResult::Unparseable(Some("empty token sequence".to_string())), ParseStats::default(), HashSet::new());
        }

        // 空白・改行をスキップして最初の有効なトークンを探す
        let first_significant = tokens.iter().find(|t| {
            !matches!(t.kind, TokenKind::Space | TokenKind::Newline)
        });

        // 先頭トークンが KwDo または KwIf なら文としてパース試行
        let is_statement_start = first_significant
            .is_some_and(|t| matches!(t.kind, TokenKind::KwDo | TokenKind::KwIf));
        if is_statement_start {
            if generic_params.is_empty() {
                match parse_statement_from_tokens_ref_with_stats(tokens.to_vec(), interner, files, typedefs) {
                    Ok((stmt, stats)) => {
                        return (
                            ParseResult::Statement(vec![BlockItem::Stmt(stmt)]),
                            stats,
                            HashSet::new(),
                        );
                    }
                    Err(_) => {} // フォールスルーして式としてパース
                }
            } else {
                match parse_statement_from_tokens_ref_with_generic_params(tokens.to_vec(), interner, files, typedefs, generic_params.clone()) {
                    Ok((stmt, stats, detected)) => {
                        return (
                            ParseResult::Statement(vec![BlockItem::Stmt(stmt)]),
                            stats,
                            detected,
                        );
                    }
                    Err(_) => {} // フォールスルーして式としてパース
                }
            }
        }

        // トップレベルにセミコロンがあれば複数文パースを試行
        if Self::has_toplevel_semicolon(tokens) {
            if generic_params.is_empty() {
                match parse_block_items_from_tokens_ref_with_stats(tokens.to_vec(), interner, files, typedefs) {
                    Ok((items, stats)) => {
                        return (
                            ParseResult::Statement(Self::strip_empty_stmts(items)),
                            stats,
                            HashSet::new(),
                        );
                    }
                    Err(_) => {} // フォールスルーして式としてパース
                }
            } else {
                match parse_block_items_from_tokens_ref_with_generic_params(tokens.to_vec(), interner, files, typedefs, generic_params.clone()) {
                    Ok((items, stats, detected)) => {
                        return (
                            ParseResult::Statement(Self::strip_empty_stmts(items)),
                            stats,
                            detected,
                        );
                    }
                    Err(_) => {} // フォールスルーして式としてパース
                }
            }
        }

        // 式としてパースを試行
        if generic_params.is_empty() {
            match parse_expression_from_tokens_ref_with_stats(tokens.to_vec(), interner, files, typedefs) {
                Ok((expr, stats)) => (
                    ParseResult::Expression(Box::new(expr)),
                    stats,
                    HashSet::new(),
                ),
                Err(err) => (ParseResult::Unparseable(Some(err.format_with_files(files))), ParseStats::default(), HashSet::new()),
            }
        } else {
            match parse_expression_from_tokens_ref_with_generic_params(tokens.to_vec(), interner, files, typedefs, generic_params) {
                Ok((expr, stats, detected)) => (
                    ParseResult::Expression(Box::new(expr)),
                    stats,
                    detected,
                ),
                Err(err) => (ParseResult::Unparseable(Some(err.format_with_files(files))), ParseStats::default(), HashSet::new()),
            }
        }
    }

    /// 全ターゲットマクロを解析
    ///
    /// MacroTable 内の全ターゲットマクロに対して analyze_macro を実行し、
    /// def-use 関係を構築して初期分類を行う。
    pub fn analyze_all_macros<'a>(
        &mut self,
        pp: &mut Preprocessor,
        apidoc: Option<&'a ApidocDict>,
        apidoc_patches: Option<&'a ApidocPatchSet>,
        fields_dict: Option<&'a FieldsDict>,
        rust_decl_dict: Option<&'a RustDeclDict>,
        mut inline_fn_dict: Option<&'a mut InlineFnDict>,
        c_fn_decl_dict: Option<&'a CFnDeclDict>,
        typedefs: &HashSet<InternedStr>,
        thx_symbols: (InternedStr, InternedStr, InternedStr),
        no_expand: NoExpandSymbols,
        perl_build_mode: crate::perl_config::PerlBuildMode,
    ) {
        // Step 1: 全マクロの初期構築（パースのみ、型推論なし）
        let mut thx_initial = HashSet::new();
        let mut pasting_initial = HashSet::new();

        // マクロ定義のリストを事前に収集（借用の問題を回避）
        //
        // 名前順に並べてから回す。`iter_target_macros()` は HashMap の反復で
        // 順序が実行ごとに変わり、そのままだと ExprId / TokenId と `##` で
        // 作られる識別子の intern 順が揺れる。また展開は `pp` の展開禁止集合
        // (NoExpandRegistry) を共有するので、相互再帰するマクロでは「どのマクロを
        // 先に展開したか」が後のマクロの展開結果に影響し得る
        // (doc/plan/macrogen-performance-plan.md §3.7)。
        let mut target_macros: Vec<MacroDef> = pp.macros().iter_target_macros().cloned().collect();
        {
            let interner = pp.interner();
            target_macros.sort_by(|a, b| interner.get(a.name).cmp(interner.get(b.name)));
        }

        for def in &target_macros {
            let (mut info, has_pasting, has_thx) = self.build_macro_info(
                def, pp, typedefs, thx_symbols, no_expand, perl_build_mode
            );
            // 名前使用解析 (mut 必要性 / 未使用 / 代入前 AddrOf)。
            // Phase 3 はこの結果を読むだけにする (GH #16/#22/#23)
            let usage = crate::local_usage::analyze_macro(
                &info.parse_result, &info.params);
            // 仮引数への書き込み / AddrOf = out-parameter (GH #27)
            if info.is_function {
                info.lvalue_params = usage.lvalue_params(&info.params);
            }
            info.local_usage = Some(usage);
            if has_pasting {
                pasting_initial.insert(def.name);
            }
            if has_thx {
                thx_initial.insert(def.name);
            }
            self.register(info);
        }

        // Step 1.5: called_functions を CFnDeclDict と照合して THX 依存を追加検出
        if let Some(c_fn_dict) = c_fn_decl_dict {
            for (name, info) in &self.macros {
                // 呼び出す関数が THX 依存かチェック
                let has_thx_from_fn_calls = info.called_functions.iter().any(|fn_name| {
                    c_fn_dict.is_thx_dependent(*fn_name)
                });
                if has_thx_from_fn_calls && !thx_initial.contains(name) {
                    thx_initial.insert(*name);
                }
            }
        }

        // Step 1.7: inline 関数の名前使用解析 (local_usage) を実行
        // (dict はこの時点で構築済み。Phase 3 は結果を読むだけ)
        if let Some(ref mut ifd) = inline_fn_dict {
            ifd.analyze_local_usage();
        }

        // Step 2: used_by を構築
        self.build_use_relations();

        // Step 3: THX の推移閉包を計算（used_by 経由）
        self.propagate_flag_via_used_by(&thx_initial, true);

        // Step 4: ## の推移閉包を計算（used_by 経由）
        self.propagate_flag_via_used_by(&pasting_initial, false);

        // Step 4.4: apidoc skip_codegen を apidoc_suppressed フラグに反映
        // （Step 4.5 / 4.6 / 4.7 で is_unavailable_for_codegen() 経由で
        //   伝播の起点として扱うため、availability チェックの前に立てる）
        if let Some(patches) = apidoc_patches {
            let interner = pp.interner();
            // return_type_override が当たる名前を控える (Tier 0 付与用)
            self.return_override_names = patches
                .return_overrides
                .keys()
                .filter_map(|n| interner.lookup(n))
                .collect();
            let macro_hits = self.apply_apidoc_suppressions(patches, interner);
            let inline_hits = inline_fn_dict
                .as_mut()
                .map(|ifd| ifd.apply_apidoc_suppressions(patches, interner))
                .unwrap_or(0);
            let total = patches.skip_codegen.len();
            let unmatched = total.saturating_sub(macro_hits + inline_hits);
            eprintln!(
                "[apidoc-suppress] skip_codegen reflected: {} macro(s) + {} inline fn(s); \
                 {} of {} entries unmatched (no such macro/inline; possibly stale skip-list)",
                macro_hits, inline_hits, unmatched, total,
            );
        }

        // Step 4.45: apidoc 戻り値型 `pair` のマクロを codegen 対象外に
        // （STR_WITH_LEN 等。カンマ式で複数値を返すため単一戻り値の Rust fn に
        //   落とせない。caller 側でトークン展開されて消えるのが通常のため
        //   used_by 伝播には乗せず、AST 呼び出しが残った caller だけを
        //   Step 4.5 の called_functions 検査で降格する）
        if let Some(apidoc_dict) = apidoc {
            let interner = pp.interner();
            let mut pair_names: Vec<&str> = Vec::new();
            for (name, info) in self.macros.iter_mut() {
                let name_str = interner.get(*name);
                if let Some(entry) = apidoc_dict.get(name_str) {
                    if entry.return_type.as_deref() == Some("pair") {
                        info.pair_return = true;
                        pair_names.push(name_str);
                    }
                }
            }
            if !pair_names.is_empty() {
                pair_names.sort_unstable(); // self.macros は HashMap。ログも決定的に
                eprintln!(
                    "[apidoc-suppress] pair-return macro(s) excluded from codegen: {}",
                    pair_names.join(", "),
                );
            }
        }

        // Step 4.5: マクロの利用不可関数呼び出しチェック
        {
            let interner = pp.interner();
            self.check_function_availability(
                rust_decl_dict,
                inline_fn_dict.as_deref(),
                interner,
            );
        }

        // Step 4.6: inline 関数の利用不可関数呼び出しチェック
        if let Some(ref mut ifd) = inline_fn_dict {
            let interner = pp.interner();
            self.check_inline_fn_availability(ifd, rust_decl_dict, interner);
        }

        // Step 4.7: クロスドメイン推移閉包の計算（macro↔inline）
        if let Some(ref mut ifd) = inline_fn_dict {
            self.propagate_unavailable_cross_domain(ifd);
        } else {
            self.propagate_unavailable_via_used_by();
        }

        // Step 5: 全マクロを unconfirmed に
        for name in self.macros.keys().copied().collect::<Vec<_>>() {
            self.unconfirmed.insert(name);
        }

        // Step 6: 依存順に型推論
        {
            let macro_table = pp.macros();
            let interner = pp.interner();
            let files = pp.files();
            self.infer_types_in_dependency_order(
                macro_table, interner, files, apidoc, fields_dict, rust_decl_dict,
                inline_fn_dict.as_deref(), typedefs
            );
        }
    }

    /// used_by を辿ってフラグを推移的に伝播
    ///
    /// is_thx が true の場合は is_thx_dependent を、false の場合は has_token_pasting を設定
    fn propagate_flag_via_used_by(&mut self, initial_set: &HashSet<InternedStr>, is_thx: bool) {
        // 初期集合のフラグを設定
        for name in initial_set {
            if let Some(info) = self.macros.get_mut(name) {
                if is_thx {
                    info.is_thx_dependent = true;
                } else {
                    info.has_token_pasting = true;
                }
            }
        }

        // used_by を辿って伝播
        let mut to_propagate: Vec<InternedStr> = initial_set.iter().copied().collect();

        while let Some(name) = to_propagate.pop() {
            let used_by_list: Vec<InternedStr> = self.macros
                .get(&name)
                .map(|info| info.used_by.iter().copied().collect())
                .unwrap_or_default();

            for user in used_by_list {
                if let Some(user_info) = self.macros.get_mut(&user) {
                    let flag = if is_thx {
                        &mut user_info.is_thx_dependent
                    } else {
                        &mut user_info.has_token_pasting
                    };
                    if !*flag {
                        *flag = true;
                        to_propagate.push(user);
                    }
                }
            }
        }
    }

    /// 関数呼び出しの利用可能性をチェック
    ///
    /// 各マクロの `called_functions` を調べ、bindings.rs にもマクロにも
    /// 存在しない関数を呼び出している場合、`calls_unavailable = true` を設定
    fn check_function_availability(
        &mut self,
        rust_decl_dict: Option<&RustDeclDict>,
        inline_fn_dict: Option<&InlineFnDict>,
        interner: &StringInterner,
    ) {
        // bindings.rs の関数名を収集
        let bindings_fns: std::collections::HashSet<&str> = rust_decl_dict
            .map(|d| d.fns.keys().map(|s| s.as_str()).collect())
            .unwrap_or_default();

        // ビルトイン関数
        let builtin_fns: std::collections::HashSet<&str> = [
            "__builtin_expect",
            "__builtin_offsetof",
            "offsetof",
            "__builtin_types_compatible_p",
            "__builtin_constant_p",
            "__builtin_choose_expr",
            "__builtin_unreachable",
            "__builtin_trap",
            "__builtin_assume",
            "__builtin_bswap16",
            "__builtin_bswap32",
            "__builtin_bswap64",
            "__builtin_popcount",
            "__builtin_clz",
            "__builtin_ctz",
            "pthread_mutex_lock",
            "pthread_mutex_unlock",
            "pthread_rwlock_rdlock",
            "pthread_rwlock_wrlock",
            "pthread_rwlock_unlock",
            "memchr",
            "memcpy",
            "memmove",
            "memset",
            "strlen",
            "strcmp",
            "strncmp",
            "strcpy",
            "strncpy",
            "ASSERT_IS_LITERAL",
            "ASSERT_IS_PTR",
            "ASSERT_NOT_PTR",
        ].into_iter().collect();

        // マクロ名の集合
        let macro_names: HashSet<InternedStr> = self.macros.keys().copied().collect();

        // 各マクロの関数呼び出しをチェック
        let macro_names_list: Vec<InternedStr> = self.macros.keys().copied().collect();
        for name in macro_names_list {
            let called_functions: Vec<InternedStr> = self.macros
                .get(&name)
                .map(|info| info.called_functions.iter().copied().collect())
                .unwrap_or_default();

            let mut has_unavailable = false;
            for called_fn in called_functions {
                let fn_name = interner.get(called_fn);

                // pair 戻り値マクロ (STR_WITH_LEN 等) は fn を生成しないため、
                // AST 上の呼び出しとして残っている caller は利用不可
                if self.macros.get(&called_fn).is_some_and(|i| i.is_not_expressible_as_fn()) {
                    has_unavailable = true;
                    break;
                }

                // マクロとして存在する場合はOK
                if macro_names.contains(&called_fn) {
                    continue;
                }

                // bindings.rs に存在する場合はOK
                if bindings_fns.contains(fn_name) {
                    continue;
                }

                // インライン関数として存在する場合はOK
                if let Some(inline_fns) = inline_fn_dict {
                    if inline_fns.get(called_fn).is_some() {
                        continue;
                    }
                }

                // ビルトイン関数の場合はOK
                if builtin_fns.contains(fn_name) {
                    continue;
                }

                // それ以外は利用不可
                has_unavailable = true;
                break;
            }

            if has_unavailable {
                if let Some(info) = self.macros.get_mut(&name) {
                    info.calls_unavailable = true;
                }
            }
        }
    }

    /// calls_unavailable を used_by 経由で伝播
    ///
    /// 初期集合は `is_unavailable_for_codegen()`（= `calls_unavailable` または
    /// `apidoc_suppressed`）が立っているマクロ。伝播時は caller に
    /// `calls_unavailable = true` を立てる（`apidoc_suppressed` は直接の skip
    /// 対象自身にしか立てないため）。
    fn propagate_unavailable_via_used_by(&mut self) {
        // 初期集合: 直接利用不可関数を呼び出すか、apidoc_suppressed なマクロ
        let initial_set: HashSet<InternedStr> = self.macros
            .iter()
            .filter(|(_, info)| info.is_unavailable_for_codegen())
            .map(|(name, _)| *name)
            .collect();

        // used_by を辿って伝播
        let mut to_propagate: Vec<InternedStr> = initial_set.into_iter().collect();

        while let Some(name) = to_propagate.pop() {
            let used_by_list: Vec<InternedStr> = self.macros
                .get(&name)
                .map(|info| info.used_by.iter().copied().collect())
                .unwrap_or_default();

            for user in used_by_list {
                if let Some(user_info) = self.macros.get_mut(&user) {
                    if !user_info.calls_unavailable {
                        user_info.calls_unavailable = true;
                        to_propagate.push(user);
                    }
                }
            }
        }
    }

    /// inline 関数の利用可能性をチェック
    ///
    /// 各 inline 関数の `called_functions` を調べ、bindings.rs にもマクロにも
    /// inline 関数にも存在しない関数を呼び出している場合、unavailable を設定
    fn check_inline_fn_availability(
        &self,
        inline_fn_dict: &mut InlineFnDict,
        rust_decl_dict: Option<&RustDeclDict>,
        interner: &StringInterner,
    ) {
        // bindings.rs の関数名を収集
        let bindings_fns: HashSet<&str> = rust_decl_dict
            .map(|d| d.fns.keys().map(|s| s.as_str()).collect())
            .unwrap_or_default();

        // ビルトイン関数（check_function_availability と同じリスト）
        let builtin_fns: HashSet<&str> = [
            "__builtin_expect",
            "__builtin_offsetof",
            "offsetof",
            "__builtin_types_compatible_p",
            "__builtin_constant_p",
            "__builtin_choose_expr",
            "__builtin_unreachable",
            "__builtin_trap",
            "__builtin_assume",
            "__builtin_bswap16",
            "__builtin_bswap32",
            "__builtin_bswap64",
            "__builtin_popcount",
            "__builtin_clz",
            "__builtin_ctz",
            "pthread_mutex_lock",
            "pthread_mutex_unlock",
            "pthread_rwlock_rdlock",
            "pthread_rwlock_wrlock",
            "pthread_rwlock_unlock",
            "memchr",
            "memcpy",
            "memmove",
            "memset",
            "strlen",
            "strcmp",
            "strncmp",
            "strcpy",
            "strncpy",
            "ASSERT_IS_LITERAL",
            "ASSERT_IS_PTR",
            "ASSERT_NOT_PTR",
        ].into_iter().collect();

        // マクロ名の集合
        let macro_names: HashSet<InternedStr> = self.macros.keys().copied().collect();

        // inline 関数の called_functions をチェック
        let entries: Vec<(InternedStr, Vec<InternedStr>)> = inline_fn_dict
            .called_functions_iter()
            .map(|(name, calls)| (*name, calls.iter().copied().collect()))
            .collect();

        for (name, called_fns) in entries {
            let mut has_unavailable = false;
            for called_fn in called_fns {
                let fn_name = interner.get(called_fn);

                // pair 戻り値マクロの呼び出しが AST に残っている場合は利用不可
                // (check_function_availability と同じ理由)
                if self.macros.get(&called_fn).is_some_and(|i| i.is_not_expressible_as_fn()) {
                    has_unavailable = true;
                    break;
                }

                if macro_names.contains(&called_fn) { continue; }
                if bindings_fns.contains(fn_name) { continue; }
                if inline_fn_dict.get(called_fn).is_some() { continue; }
                if builtin_fns.contains(fn_name) { continue; }

                has_unavailable = true;
                break;
            }

            if has_unavailable {
                inline_fn_dict.set_calls_unavailable(name);
            }
        }
    }

    /// マクロ↔inline 関数のクロスドメイン推移閉包を計算
    ///
    /// macro→macro, inline→inline, macro→inline, inline→macro の
    /// 全方向の利用不可伝播を fixpoint ループで実行する。
    ///
    /// 被呼び出し先の判定は `is_unavailable_for_codegen()` を使う
    /// （`calls_unavailable` または `apidoc_suppressed` のいずれか）。
    /// caller に立てるフラグは常に `calls_unavailable = true`
    /// （`apidoc_suppressed` は直接の skip 対象自身にしか立てない）。
    fn propagate_unavailable_cross_domain(
        &mut self,
        inline_fn_dict: &mut InlineFnDict,
    ) {
        loop {
            let mut changed = false;

            // (a) macro → macro: used_by 経由の伝播
            let macro_names: Vec<InternedStr> = self.macros.keys().copied().collect();
            for name in &macro_names {
                if !self.macros.get(name)
                    .map(|i| i.is_unavailable_for_codegen())
                    .unwrap_or(false)
                {
                    continue;
                }
                let used_by_list: Vec<InternedStr> = self.macros
                    .get(name)
                    .map(|info| info.used_by.iter().copied().collect())
                    .unwrap_or_default();
                for user in used_by_list {
                    if let Some(user_info) = self.macros.get_mut(&user) {
                        if !user_info.calls_unavailable {
                            user_info.calls_unavailable = true;
                            changed = true;
                        }
                    }
                }
            }

            // (b) inline → inline: inline の called_functions が
            //     unavailable な inline を含む場合、自身も unavailable
            let inline_entries: Vec<(InternedStr, Vec<InternedStr>)> = inline_fn_dict
                .called_functions_iter()
                .map(|(name, calls)| (*name, calls.iter().copied().collect()))
                .collect();
            for (name, calls) in &inline_entries {
                if inline_fn_dict.is_calls_unavailable(*name) {
                    continue;
                }
                let has_unavailable_inline = calls.iter().any(|called| {
                    inline_fn_dict.get(*called).is_some()
                        && inline_fn_dict.is_unavailable_for_codegen(*called)
                });
                if has_unavailable_inline {
                    inline_fn_dict.set_calls_unavailable(*name);
                    changed = true;
                }
            }

            // (c) macro → inline: マクロの called_functions が
            //     unavailable な inline を含む場合、マクロも unavailable
            for name in &macro_names {
                if self.macros.get(name)
                    .map(|i| i.calls_unavailable)
                    .unwrap_or(false)
                {
                    continue;
                }
                let called_fns: Vec<InternedStr> = self.macros
                    .get(name)
                    .map(|info| info.called_functions.iter().copied().collect())
                    .unwrap_or_default();
                let has_unavailable_inline = called_fns.iter().any(|called| {
                    inline_fn_dict.get(*called).is_some()
                        && inline_fn_dict.is_unavailable_for_codegen(*called)
                });
                if has_unavailable_inline {
                    if let Some(info) = self.macros.get_mut(name) {
                        info.calls_unavailable = true;
                        changed = true;
                    }
                }
            }

            // (d) inline → macro: inline の called_functions が
            //     unavailable なマクロを含む場合、inline も unavailable
            for (name, calls) in &inline_entries {
                if inline_fn_dict.is_calls_unavailable(*name) {
                    continue;
                }
                let has_unavailable_macro = calls.iter().any(|called| {
                    self.macros.get(called)
                        .map(|info| info.is_unavailable_for_codegen())
                        .unwrap_or(false)
                });
                if has_unavailable_macro {
                    inline_fn_dict.set_calls_unavailable(*name);
                    changed = true;
                }
            }

            if !changed {
                break;
            }
        }
    }

    /// 依存順に型推論を実行
    fn infer_types_in_dependency_order<'a>(
        &mut self,
        macro_table: &MacroTable,
        interner: &'a StringInterner,
        files: &FileRegistry,
        apidoc: Option<&'a ApidocDict>,
        fields_dict: Option<&'a FieldsDict>,
        rust_decl_dict: Option<&'a RustDeclDict>,
        inline_fn_dict: Option<&'a InlineFnDict>,
        typedefs: &HashSet<InternedStr>,
    ) {
        // 確定済みマクロの戻り値型キャッシュ（O(N²) を避けるため）
        let mut return_types_cache: HashMap<String, String> = HashMap::new();
        // 確定済みマクロのパラメータ型キャッシュ（ネストしたマクロ呼び出しからの型伝播用）
        let mut param_types_cache: HashMap<String, Vec<(String, String)>> = HashMap::new();

        loop {
            let candidates = self.get_inference_candidates();
            if candidates.is_empty() {
                // 残りの未確定マクロにも型推論を実行（apidoc 情報を適用するため）。
                // HashSet 順序の揺れを排除するためソートする (決定的生成)。
                let mut remaining: Vec<_> = self.unconfirmed.iter().copied().collect();
                remaining.sort();
                for name in remaining {
                    // パラメータを取得
                    let params: Vec<InternedStr> = macro_table
                        .get(name)
                        .map(|def| match &def.kind {
                            MacroKind::Function { params, .. } => params.clone(),
                            MacroKind::Object => vec![],
                        })
                        .unwrap_or_default();

                    // 型推論を実行（apidoc 型情報を適用）
                    self.infer_macro_types(
                        name, &params, interner, files, apidoc, fields_dict, rust_decl_dict, inline_fn_dict, typedefs,
                        &return_types_cache, &param_types_cache,
                    );

                    // apidoc から型が確定した場合は confirmed に。
                    // Statement マクロは戻り値 () 固定なので、引数制約が
                    // 揃っていれば確定とする。
                    // 本体が Rust fn として表現不能 (宣言マクロ等) なら確定させない。
                    let is_confirmed = self.macros.get(&name)
                        .map(|info| {
                            !info.stmt_unrepresentable
                                && (info.get_return_type().is_some()
                                    || info.is_statement_with_resolvable_params())
                        })
                        .unwrap_or(false);

                    if is_confirmed {
                        if let Some((macro_name, return_type)) = self.get_macro_return_type(name, interner) {
                            return_types_cache.insert(macro_name, return_type);
                        }
                        self.mark_confirmed(name);
                        self.cache_param_types_to(name, interner, &mut param_types_cache);
                    } else {
                        self.move_to_unknown(name);
                    }
                }
                break;
            }

            for name in candidates {
                // パラメータを取得
                let params: Vec<InternedStr> = macro_table
                    .get(name)
                    .map(|def| match &def.kind {
                        MacroKind::Function { params, .. } => params.clone(),
                        MacroKind::Object => vec![],
                    })
                    .unwrap_or_default();

                // 型推論を実行（キャッシュを渡す）
                self.infer_macro_types(
                    name, &params, interner, files, apidoc, fields_dict, rust_decl_dict, inline_fn_dict, typedefs,
                    &return_types_cache, &param_types_cache,
                );

                // 推論結果に基づいて分類
                let is_confirmed = self.macros.get(&name)
                    .map(|info| {
                        // 戻り値型が決まっていれば confirmed とする
                        // MacroInferInfo::get_return_type() を使用（ルート式の型も考慮）。
                        // Statement マクロは戻り値 () 固定なので、引数制約が
                        // 揃っていれば確定とする。
                        // 本体が Rust fn として表現不能 (宣言マクロ等) なら確定させない。
                        !info.stmt_unrepresentable
                            && (info.get_return_type().is_some()
                                || info.is_statement_with_resolvable_params())
                    })
                    .unwrap_or(false);

                if is_confirmed {
                    // キャッシュに戻り値型を追加
                    if let Some((macro_name, return_type)) = self.get_macro_return_type(name, interner) {
                        return_types_cache.insert(macro_name, return_type);
                    }
                    self.mark_confirmed(name);
                    self.cache_param_types_to(name, interner, &mut param_types_cache);
                } else {
                    self.move_to_unknown(name);
                }
            }
        }

        // ローカルキャッシュを self.macro_param_types に同期
        self.macro_param_types = param_types_cache;
    }

    /// 式が typedef 名を「値」として参照しているか (再帰)。
    ///
    /// `sizeof(T)` / キャストの型部は値使用ではないので走査しない。
    /// collect_uses_from_expr と同じ走査形だが、目的が異なるので分ける。
    pub fn expr_uses_typedef_as_value(expr: &Expr, typedefs: &HashSet<InternedStr>) -> bool {
        match &expr.kind {
            ExprKind::Ident(name) => typedefs.contains(name),
            ExprKind::Call { func, args } => {
                // 関数位置の Ident は値使用とみなさない (呼び出し名)
                let func_hit = match &func.kind {
                    ExprKind::Ident(_) => false,
                    _ => Self::expr_uses_typedef_as_value(func, typedefs),
                };
                func_hit || args.iter().any(|a| Self::expr_uses_typedef_as_value(a, typedefs))
            }
            ExprKind::Binary { lhs, rhs, .. }
            | ExprKind::Assign { lhs, rhs, .. }
            | ExprKind::Comma { lhs, rhs } => {
                Self::expr_uses_typedef_as_value(lhs, typedefs)
                    || Self::expr_uses_typedef_as_value(rhs, typedefs)
            }
            ExprKind::Cast { expr: inner, .. }
            | ExprKind::PreInc(inner)
            | ExprKind::PreDec(inner)
            | ExprKind::PostInc(inner)
            | ExprKind::PostDec(inner)
            | ExprKind::AddrOf(inner)
            | ExprKind::Deref(inner)
            | ExprKind::UnaryPlus(inner)
            | ExprKind::UnaryMinus(inner)
            | ExprKind::BitNot(inner)
            | ExprKind::LogNot(inner) => Self::expr_uses_typedef_as_value(inner, typedefs),
            ExprKind::Index { expr: base, index } => {
                Self::expr_uses_typedef_as_value(base, typedefs)
                    || Self::expr_uses_typedef_as_value(index, typedefs)
            }
            ExprKind::Member { expr: base, .. } | ExprKind::PtrMember { expr: base, .. } => {
                Self::expr_uses_typedef_as_value(base, typedefs)
            }
            ExprKind::Conditional { cond, then_expr, else_expr } => {
                Self::expr_uses_typedef_as_value(cond, typedefs)
                    || Self::expr_uses_typedef_as_value(then_expr, typedefs)
                    || Self::expr_uses_typedef_as_value(else_expr, typedefs)
            }
            _ => false,
        }
    }

    /// 式から使用される関数/マクロを再帰的に収集
    pub fn collect_uses_from_expr(
        expr: &Expr,
        uses: &mut HashSet<InternedStr>,
    ) {
        match &expr.kind {
            ExprKind::Call { func, args } => {
                // 関数名を収集
                if let ExprKind::Ident(name) = &func.kind {
                    uses.insert(*name);
                }
                Self::collect_uses_from_expr(func, uses);
                for arg in args {
                    Self::collect_uses_from_expr(arg, uses);
                }
            }
            ExprKind::Ident(name) => {
                uses.insert(*name);
            }
            ExprKind::Binary { lhs, rhs, .. } => {
                Self::collect_uses_from_expr(lhs, uses);
                Self::collect_uses_from_expr(rhs, uses);
            }
            ExprKind::Cast { expr: inner, .. }
            | ExprKind::PreInc(inner)
            | ExprKind::PreDec(inner)
            | ExprKind::PostInc(inner)
            | ExprKind::PostDec(inner)
            | ExprKind::AddrOf(inner)
            | ExprKind::Deref(inner)
            | ExprKind::UnaryPlus(inner)
            | ExprKind::UnaryMinus(inner)
            | ExprKind::BitNot(inner)
            | ExprKind::LogNot(inner)
            | ExprKind::Sizeof(inner) => {
                Self::collect_uses_from_expr(inner, uses);
            }
            ExprKind::Index { expr: base, index } => {
                Self::collect_uses_from_expr(base, uses);
                Self::collect_uses_from_expr(index, uses);
            }
            ExprKind::Member { expr: base, .. } | ExprKind::PtrMember { expr: base, .. } => {
                Self::collect_uses_from_expr(base, uses);
            }
            ExprKind::Conditional { cond, then_expr, else_expr } => {
                Self::collect_uses_from_expr(cond, uses);
                Self::collect_uses_from_expr(then_expr, uses);
                Self::collect_uses_from_expr(else_expr, uses);
            }
            ExprKind::Assign { lhs, rhs, .. } => {
                Self::collect_uses_from_expr(lhs, uses);
                Self::collect_uses_from_expr(rhs, uses);
            }
            ExprKind::Comma { lhs, rhs } => {
                Self::collect_uses_from_expr(lhs, uses);
                Self::collect_uses_from_expr(rhs, uses);
            }
            ExprKind::BuiltinCall { args, .. } => {
                for arg in args {
                    if let crate::ast::BuiltinArg::Expr(e) = arg {
                        Self::collect_uses_from_expr(e, uses);
                    }
                }
            }
            ExprKind::Assert { condition, .. } => {
                Self::collect_uses_from_expr(condition, uses);
            }
            _ => {}
        }
    }

    /// 式から関数呼び出しのみを再帰的に収集（識別子は含めない）
    pub fn collect_function_calls_from_expr(
        expr: &Expr,
        calls: &mut HashSet<InternedStr>,
    ) {
        match &expr.kind {
            ExprKind::Call { func, args } => {
                // 関数名を収集（直接呼び出しの場合のみ）
                if let ExprKind::Ident(name) = &func.kind {
                    calls.insert(*name);
                }
                Self::collect_function_calls_from_expr(func, calls);
                for arg in args {
                    Self::collect_function_calls_from_expr(arg, calls);
                }
            }
            ExprKind::Binary { lhs, rhs, .. } => {
                Self::collect_function_calls_from_expr(lhs, calls);
                Self::collect_function_calls_from_expr(rhs, calls);
            }
            ExprKind::Cast { expr: inner, .. }
            | ExprKind::PreInc(inner)
            | ExprKind::PreDec(inner)
            | ExprKind::PostInc(inner)
            | ExprKind::PostDec(inner)
            | ExprKind::AddrOf(inner)
            | ExprKind::Deref(inner)
            | ExprKind::UnaryPlus(inner)
            | ExprKind::UnaryMinus(inner)
            | ExprKind::BitNot(inner)
            | ExprKind::LogNot(inner)
            | ExprKind::Sizeof(inner) => {
                Self::collect_function_calls_from_expr(inner, calls);
            }
            ExprKind::Index { expr: base, index } => {
                Self::collect_function_calls_from_expr(base, calls);
                Self::collect_function_calls_from_expr(index, calls);
            }
            ExprKind::Member { expr: base, .. } | ExprKind::PtrMember { expr: base, .. } => {
                Self::collect_function_calls_from_expr(base, calls);
            }
            ExprKind::Conditional { cond, then_expr, else_expr } => {
                Self::collect_function_calls_from_expr(cond, calls);
                Self::collect_function_calls_from_expr(then_expr, calls);
                Self::collect_function_calls_from_expr(else_expr, calls);
            }
            ExprKind::Assign { lhs, rhs, .. } => {
                Self::collect_function_calls_from_expr(lhs, calls);
                Self::collect_function_calls_from_expr(rhs, calls);
            }
            ExprKind::Comma { lhs, rhs } => {
                Self::collect_function_calls_from_expr(lhs, calls);
                Self::collect_function_calls_from_expr(rhs, calls);
            }
            ExprKind::StmtExpr(compound) => {
                Self::collect_function_calls_from_block_items(&compound.items, calls);
            }
            ExprKind::BuiltinCall { args, .. } => {
                for arg in args {
                    if let crate::ast::BuiltinArg::Expr(e) = arg {
                        Self::collect_function_calls_from_expr(e, calls);
                    }
                }
            }
            ExprKind::Assert { condition, .. } => {
                Self::collect_function_calls_from_expr(condition, calls);
            }
            _ => {}
        }
    }

    /// ブロックアイテムから関数呼び出しを収集
    pub fn collect_function_calls_from_block_items(
        items: &[BlockItem],
        calls: &mut HashSet<InternedStr>,
    ) {
        for item in items {
            match item {
                BlockItem::Stmt(stmt) => {
                    Self::collect_function_calls_from_stmt(stmt, calls);
                }
                BlockItem::Decl(decl) => {
                    Self::collect_function_calls_from_decl(decl, calls);
                }
            }
        }
    }

    /// 宣言の初期化子から関数呼び出しを収集
    fn collect_function_calls_from_decl(
        decl: &crate::ast::Declaration,
        calls: &mut HashSet<InternedStr>,
    ) {
        for init_decl in &decl.declarators {
            if let Some(init) = &init_decl.init {
                Self::collect_function_calls_from_initializer(init, calls);
            }
        }
    }

    /// 初期化子から関数呼び出しを収集
    fn collect_function_calls_from_initializer(
        init: &crate::ast::Initializer,
        calls: &mut HashSet<InternedStr>,
    ) {
        match init {
            crate::ast::Initializer::Expr(expr) => {
                Self::collect_function_calls_from_expr(expr, calls);
            }
            crate::ast::Initializer::List(items) => {
                for item in items {
                    Self::collect_function_calls_from_initializer(&item.init, calls);
                }
            }
        }
    }

    /// 文から関数呼び出しを収集
    fn collect_function_calls_from_stmt(
        stmt: &crate::ast::Stmt,
        calls: &mut HashSet<InternedStr>,
    ) {
        use crate::ast::{Stmt, ForInit};
        match stmt {
            Stmt::Expr(Some(expr), _) => {
                Self::collect_function_calls_from_expr(expr, calls);
            }
            Stmt::If { cond, then_stmt, else_stmt, .. } => {
                Self::collect_function_calls_from_expr(cond, calls);
                Self::collect_function_calls_from_stmt(then_stmt, calls);
                if let Some(else_s) = else_stmt {
                    Self::collect_function_calls_from_stmt(else_s, calls);
                }
            }
            Stmt::While { cond, body, .. } => {
                Self::collect_function_calls_from_expr(cond, calls);
                Self::collect_function_calls_from_stmt(body, calls);
            }
            Stmt::DoWhile { body, cond, .. } => {
                Self::collect_function_calls_from_stmt(body, calls);
                Self::collect_function_calls_from_expr(cond, calls);
            }
            Stmt::For { init, cond, step, body, .. } => {
                if let Some(for_init) = init {
                    match for_init {
                        ForInit::Expr(expr) => {
                            Self::collect_function_calls_from_expr(expr, calls);
                        }
                        ForInit::Decl(_) => {
                            // 宣言内の初期化子は今回はスキップ
                        }
                    }
                }
                if let Some(cond_expr) = cond {
                    Self::collect_function_calls_from_expr(cond_expr, calls);
                }
                if let Some(step_expr) = step {
                    Self::collect_function_calls_from_expr(step_expr, calls);
                }
                Self::collect_function_calls_from_stmt(body, calls);
            }
            Stmt::Compound(compound) => {
                Self::collect_function_calls_from_block_items(&compound.items, calls);
            }
            Stmt::Return(Some(expr), _) => {
                Self::collect_function_calls_from_expr(expr, calls);
            }
            Stmt::Switch { expr, body, .. } => {
                Self::collect_function_calls_from_expr(expr, calls);
                Self::collect_function_calls_from_stmt(body, calls);
            }
            Stmt::Label { stmt, .. } | Stmt::Case { stmt, .. } | Stmt::Default { stmt, .. } => {
                Self::collect_function_calls_from_stmt(stmt, calls);
            }
            _ => {}
        }
    }

    // ========================================================================
    // Phase 2: パラメータ/戻り値型の確定
    // ========================================================================

    /// 全マクロのパラメータ型・戻り値型・const/mut・bool を確定する。
    /// `infer_types_in_dependency_order()` の後に呼ぶ。
    pub fn resolve_param_and_return_types(
        &mut self,
        interner: &mut StringInterner,
        rust_decl_dict: Option<&crate::rust_decl::RustDeclDict>,
        inline_fn_dict: &crate::inline_fn::InlineFnDict,
    ) {
        // ── 戻り値型の topological 伝播 ──
        // build_macro_info 時には callee マクロの戻り値型が未確定のため、
        // `cond ? HEK_KEY(...) : NULL` のような式は then ブランチ型不明で
        // void * にフォールバックしていた。ここで依存順に再評価し、
        // 各マクロの type_env に return_constraint として追加する。
        // 後段の const/mut/bool 推論より前に行う必要はない (独立) が、
        // 同じ topological 結果を 2 回計算しないよう先に走らせる。
        self.propagate_macro_return_types(interner);

        // 依存順にソート（リーフマクロ先頭）
        let sorted = self.topological_sort_for_resolve(interner);

        // 外部関数の const パラメータ情報を収集
        let mut callee_const_params: HashMap<InternedStr, HashSet<usize>> = HashMap::new();
        Self::seed_callee_const(interner, rust_decl_dict, inline_fn_dict, &mut callee_const_params);

        // 外部関数の bool 戻り値情報を収集
        let mut bool_return_set: HashSet<InternedStr> = HashSet::new();
        Self::seed_bool_returns(interner, rust_decl_dict, inline_fn_dict, &mut bool_return_set);

        // 依存順で解析
        for name in &sorted {
            let info = match self.macros.get(name) {
                Some(info) => info,
                None => continue,
            };
            if !info.is_parseable() || info.calls_unavailable || !info.is_function {
                continue;
            }

            // ── const/mut 推論 ──
            let must_mut = crate::rust_codegen::collect_must_mut_pointer_params(
                &info.parse_result,
                &info.params,
                &callee_const_params,
            );
            let mut const_positions = HashSet::new();
            for (i, param) in info.params.iter().enumerate() {
                if !must_mut.contains(&param.name) {
                    // param_to_exprs 経由で型がポインタか確認
                    if Self::param_has_pointer_type_static(&info.type_env, param) {
                        const_positions.insert(i);
                    }
                }
            }
            if !const_positions.is_empty() {
                callee_const_params.insert(*name, const_positions.clone());
            }

            // ── bool 戻り値推論 ──
            let is_bool = if let ParseResult::Expression(expr) = &info.parse_result {
                crate::rust_codegen::is_boolean_expr_with_context(
                    expr, &bool_return_set, &bool_return_set,
                )
            } else {
                false
            };
            if is_bool {
                bool_return_set.insert(*name);
            }

            // 結果を格納（可変参照を取り直す）
            let info_mut = self.macros.get_mut(name).unwrap();
            info_mut.const_pointer_positions = const_positions;
            info_mut.is_bool_return = is_bool;
        }
    }

    /// 依存順 (リーフ先頭) で各マクロの戻り値型を構造的に伝播する。
    ///
    /// `resolve_param_and_return_types` の補助。conditional 式
    /// (`cond ? then : else`) の戻り値型推論は `compute_conditional_type_str`
    /// (semantic.rs) が build_macro_info 時に処理しているが、その時点では
    /// マクロ→マクロ呼出の戻り値型は不明 (`HEK_KEY` 等は他マクロから定義)
    /// で、`*mut c_void` (NULL ブランチ由来) にフォールバックしてしまう。
    ///
    /// 本ステップでは topological 順に各マクロの戻り値型を `macro_returns`
    /// に蓄積し、Call/Conditional をその情報で再評価して
    /// `type_env.return_constraints` に高優先度で追加する。
    fn propagate_macro_return_types(&mut self, interner: &StringInterner) {
        let sorted = self.topological_sort_for_resolve(interner);
        let mut macro_returns: HashMap<InternedStr, TypeRepr> = HashMap::new();

        for name in &sorted {
            // 不変借用スコープ内で「式の id」と「再評価結果」だけ取り出し、
            // ブロックを抜けてから可変借用で書き戻す (borrow チェッカー対応)。
            let computed: Option<(crate::ast::ExprId, TypeRepr)> = {
                let info = match self.macros.get(name) {
                    Some(i) => i,
                    None => continue,
                };
                if !info.is_parseable() || info.calls_unavailable || !info.is_function {
                    continue;
                }
                let ParseResult::Expression(ref expr) = info.parse_result else {
                    continue;
                };
                compute_macro_return_type(expr, &info.type_env, &macro_returns)
                    .map(|ty| (expr.id, ty))
            };

            if let Some((expr_id, ret_ty)) = computed {
                macro_returns.insert(*name, ret_ty.clone());
                let info_mut = self.macros.get_mut(name).unwrap();
                info_mut.type_env.add_return_constraint(TypeConstraint::new(
                    expr_id,
                    ret_ty,
                    "macro return propagated from callee macros",
                ));
            }

            // 自マクロの式中の Call(callee_macro, ...) で、build_macro_info
            // 時に semantic.rs の stale な return_types_cache から付いた
            // `Parsed { raw: "*mut c_void" }` のような void pointer 制約を、
            // propagated の具体ポインタ型で差し替える。
            //
            // **条件付き差し替え**: stale 側が void * かつ propagated 側が
            // 具体ポインタの場合**のみ**、void * 制約を除去する。
            // これにより HvENAME (callee の cached value が `void*` で誤って
            // いた) は修正できる一方、apidoc が `void *` を意図して宣言している
            // (HeKEY 等) ケースは触らないので signature/body 整合を壊さない。
            let updates: Vec<(crate::ast::ExprId, TypeRepr)> = {
                let info = self.macros.get(name).unwrap();
                let mut acc = Vec::new();
                collect_macro_call_updates(&info.parse_result, &macro_returns, &mut acc);
                acc
            };
            if !updates.is_empty() {
                let info_mut = self.macros.get_mut(name).unwrap();
                for (eid, ty) in updates {
                    if !ty.is_concrete_pointer() {
                        continue;
                    }
                    if let Some(cs) = info_mut.type_env.expr_constraints.get_mut(&eid) {
                        let mut should_replace = false;
                        cs.retain(|c| {
                            let stale = c.context.starts_with("return type of macro ")
                                && c.ty.is_void_pointer();
                            if stale {
                                should_replace = true;
                                false
                            } else {
                                true
                            }
                        });
                        if should_replace {
                            cs.push(TypeConstraint::new(
                                eid,
                                ty,
                                "return type from propagated callee macro (void* override)",
                            ));
                        }
                    }
                }
            }
        }
    }

    /// 解析用のトポロジカルソート（リーフ先頭）
    ///
    /// 同時に ready になるマクロと、循環で残ったマクロは、名前の文字列順に
    /// 並べる。`HashMap` / `HashSet` の反復順のままだと順序が実行ごとに変わる。
    /// この順序は `macro_returns` / `callee_const_params` / `bool_return_set` を
    /// 「callee を先に書き、caller が後で読む」ために使うので、`uses` に辺が
    /// 無い呼び出し関係 (object-like マクロ経由の別名、展開失敗で `uses` が
    /// 空になったマクロ) や循環があると、戻り値型・const・bool の推論結果まで
    /// 揺れ得る。Phase 3 の `topological_sort_macros` と同じ決め方。
    fn topological_sort_for_resolve(&self, interner: &StringInterner) -> Vec<InternedStr> {
        use std::collections::VecDeque;
        let by_name = |a: &InternedStr, b: &InternedStr| interner.get(*a).cmp(interner.get(*b));
        let target_macros: HashSet<InternedStr> = self.macros.iter()
            .filter(|(_, info)| info.is_target && info.has_body && info.is_function)
            .map(|(n, _)| *n)
            .collect();

        let mut in_degree: HashMap<InternedStr, usize> = HashMap::new();
        for &name in &target_macros {
            in_degree.entry(name).or_insert(0);
            if let Some(info) = self.macros.get(&name) {
                for used in &info.uses {
                    if target_macros.contains(used) {
                        *in_degree.entry(name).or_insert(0) += 1;
                    }
                }
            }
        }

        let mut zeros: Vec<InternedStr> = in_degree.iter()
            .filter(|(_, deg)| **deg == 0)
            .map(|(&name, _)| name)
            .collect();
        zeros.sort_by(by_name);
        let mut queue: VecDeque<InternedStr> = zeros.into();
        let mut result = Vec::new();
        while let Some(name) = queue.pop_front() {
            result.push(name);
            if let Some(info) = self.macros.get(&name) {
                let mut newly_ready: Vec<InternedStr> = Vec::new();
                for user in &info.used_by {
                    if let Some(deg) = in_degree.get_mut(user) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            newly_ready.push(*user);
                        }
                    }
                }
                newly_ready.sort_by(by_name);
                queue.extend(newly_ready);
            }
        }
        // 残り（循環）を追加
        let emitted: HashSet<InternedStr> = result.iter().copied().collect();
        let mut remaining: Vec<InternedStr> = target_macros.iter()
            .copied()
            .filter(|name| !emitted.contains(name))
            .collect();
        remaining.sort_by(by_name);
        result.extend(remaining);
        result
    }

    /// パラメータがポインタ型を持つか（static 版、&self 不要）
    fn param_has_pointer_type_static(type_env: &crate::type_env::TypeEnv, param: &MacroParam) -> bool {
        if let Some(expr_ids) = type_env.param_to_exprs.get(&param.name) {
            for expr_id in expr_ids {
                if let Some(constraints) = type_env.expr_constraints.get(expr_id) {
                    for c in constraints {
                        if c.ty.has_outer_pointer() {
                            return true;
                        }
                    }
                }
            }
        }
        let expr_id = param.expr_id();
        if let Some(constraints) = type_env.expr_constraints.get(&expr_id) {
            for c in constraints {
                if c.ty.has_outer_pointer() {
                    return true;
                }
            }
        }
        false
    }

    /// bindings.rs/inline 関数の const パラメータ情報を収集
    fn seed_callee_const(
        interner: &mut StringInterner,
        rust_decl_dict: Option<&crate::rust_decl::RustDeclDict>,
        inline_fn_dict: &crate::inline_fn::InlineFnDict,
        callee_const: &mut HashMap<InternedStr, HashSet<usize>>,
    ) {
        if let Some(dict) = rust_decl_dict {
            // 名前順に回す (未 intern の関数名の ID を HashMap の反復順から切り離す)
            let mut fns: Vec<_> = dict.fns.iter().collect();
            fns.sort_unstable_by_key(|(name, _)| *name);
            for (name, func) in fns {
                let name_id = interner.intern(name);
                let mut positions = HashSet::new();
                for (i, param) in func.params.iter().enumerate() {
                    // syn の出力は "* const" (スペースあり) の場合がある
                    let normalized = param.ty.replace(" ", "");
                    if normalized.contains("*const") {
                        positions.insert(i);
                    }
                }
                if !positions.is_empty() {
                    callee_const.insert(name_id, positions);
                }
            }
        }
        for (name_id, fn_info) in inline_fn_dict.iter() {
            let mut positions = HashSet::new();
            for dd in &fn_info.declarator.derived {
                if let crate::ast::DerivedDecl::Function(param_list) = dd {
                    for (i, param) in param_list.params.iter().enumerate() {
                        if let Some(ref decl) = param.declarator {
                            let pointer_count = decl.derived.iter().filter(|d| {
                                matches!(d, crate::ast::DerivedDecl::Pointer(_))
                            }).count();
                            // Rust の外側ポインタが *const になるのは
                            // 「指し先が const」のとき:
                            // - `const char *key` — const は DeclSpecs 側
                            //   (pointee const)。単一ポインタなら外側 = *const。
                            //   perl の inline fn (5.44 で hv_common_key_len 等が
                            //   inline 化) はほぼこの形
                            // - `T * const *` のような多段は中間ポインタの
                            //   qual に付く (従来からの検査)
                            // なお `char * const p` (束縛のみ const) を従来検査が
                            // *const 扱いする不正確さは既存挙動として維持
                            let has_const = (pointer_count == 1
                                    && param.specs.qualifiers.is_const)
                                || decl.derived.iter().any(|d| {
                                    matches!(d, crate::ast::DerivedDecl::Pointer(q) if q.is_const)
                                });
                            if has_const && pointer_count > 0 {
                                positions.insert(i);
                            }
                        }
                    }
                    break;
                }
            }
            if !positions.is_empty() {
                callee_const.insert(*name_id, positions);
            }
        }
    }

    /// bindings.rs/inline 関数の bool 戻り値情報を収集
    fn seed_bool_returns(
        interner: &mut StringInterner,
        rust_decl_dict: Option<&crate::rust_decl::RustDeclDict>,
        inline_fn_dict: &crate::inline_fn::InlineFnDict,
        bool_returns: &mut HashSet<InternedStr>,
    ) {
        if let Some(dict) = rust_decl_dict {
            // 名前順に回す (seed_callee_const と同じ理由)
            let mut fns: Vec<_> = dict.fns.iter().collect();
            fns.sort_unstable_by_key(|(name, _)| *name);
            for (name, func) in fns {
                if func.ret_ty.as_deref() == Some("bool") {
                    let name_id = interner.intern(name);
                    bool_returns.insert(name_id);
                }
            }
        }
        for (name_id, fn_info) in inline_fn_dict.iter() {
            let has_bool = fn_info.specs.type_specs.iter()
                .any(|ts| matches!(ts, crate::ast::TypeSpec::Bool));
            if has_bool {
                bool_returns.insert(*name_id);
            }
        }
    }
}

impl Default for MacroInferContext {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Macro return type の topological 伝播 (resolve_param_and_return_types から使う)
// ============================================================================

/// マクロ式の戻り値型を、既に解決済の callee マクロ群 (`macro_returns`) を
/// 参照しつつ構造的に再評価する。Conditional の場合は両ブランチの型を比べ、
/// `void *` と具体ポインタの組合せなら具体側を採用する (C 三項演算の慣例)。
/// マクロ M の `parse_result` を再帰 walk し、`Call(Ident(name), args)` で
/// `macro_returns` に登録済の callee マクロを呼んでいる箇所を集める。
/// 戻り値は (call 式の `ExprId`, callee の戻り値型) の列。
fn collect_macro_call_updates(
    parse_result: &ParseResult,
    macro_returns: &HashMap<InternedStr, TypeRepr>,
    acc: &mut Vec<(crate::ast::ExprId, TypeRepr)>,
) {
    match parse_result {
        ParseResult::Expression(e) => visit_expr_for_calls(e, macro_returns, acc),
        ParseResult::Statement(items) => {
            for it in items {
                if let BlockItem::Stmt(stmt) = it {
                    visit_stmt_for_calls(stmt, macro_returns, acc);
                }
            }
        }
        ParseResult::Unparseable(_) => {}
    }
}

fn visit_expr_for_calls(
    expr: &Expr,
    macro_returns: &HashMap<InternedStr, TypeRepr>,
    acc: &mut Vec<(crate::ast::ExprId, TypeRepr)>,
) {
    if let ExprKind::Call { func, args } = &expr.kind {
        if let ExprKind::Ident(callee) = &func.kind {
            if let Some(ty) = macro_returns.get(callee) {
                acc.push((expr.id, ty.clone()));
            }
        }
        visit_expr_for_calls(func, macro_returns, acc);
        for a in args {
            visit_expr_for_calls(a, macro_returns, acc);
        }
        return;
    }
    walk_expr_children(expr, &mut |e| visit_expr_for_calls(e, macro_returns, acc));
}

fn visit_stmt_for_calls(
    stmt: &crate::ast::Stmt,
    macro_returns: &HashMap<InternedStr, TypeRepr>,
    acc: &mut Vec<(crate::ast::ExprId, TypeRepr)>,
) {
    use crate::ast::Stmt;
    match stmt {
        Stmt::Compound(c) => {
            for it in &c.items {
                if let BlockItem::Stmt(s) = it {
                    visit_stmt_for_calls(s, macro_returns, acc);
                }
            }
        }
        Stmt::Expr(Some(e), _) | Stmt::Return(Some(e), _) => {
            visit_expr_for_calls(e, macro_returns, acc)
        }
        Stmt::If { cond, then_stmt, else_stmt, .. } => {
            visit_expr_for_calls(cond, macro_returns, acc);
            visit_stmt_for_calls(then_stmt, macro_returns, acc);
            if let Some(es) = else_stmt {
                visit_stmt_for_calls(es, macro_returns, acc);
            }
        }
        Stmt::While { cond, body, .. } | Stmt::DoWhile { body, cond, .. } => {
            visit_expr_for_calls(cond, macro_returns, acc);
            visit_stmt_for_calls(body, macro_returns, acc);
        }
        Stmt::For { init, cond, step, body, .. } => {
            if let Some(crate::ast::ForInit::Expr(e)) = init {
                visit_expr_for_calls(e, macro_returns, acc);
            }
            if let Some(c) = cond {
                visit_expr_for_calls(c, macro_returns, acc);
            }
            if let Some(s) = step {
                visit_expr_for_calls(s, macro_returns, acc);
            }
            visit_stmt_for_calls(body, macro_returns, acc);
        }
        Stmt::Switch { expr, body, .. } => {
            visit_expr_for_calls(expr, macro_returns, acc);
            visit_stmt_for_calls(body, macro_returns, acc);
        }
        Stmt::Case { expr, stmt, .. } => {
            visit_expr_for_calls(expr, macro_returns, acc);
            visit_stmt_for_calls(stmt, macro_returns, acc);
        }
        Stmt::Default { stmt, .. } | Stmt::Label { stmt, .. } => {
            visit_stmt_for_calls(stmt, macro_returns, acc);
        }
        _ => {}
    }
}

/// `Expr` の子ノードを構造的に列挙する小ヘルパ。Call の特殊扱いは呼出側で行う前提。
fn walk_expr_children<F: FnMut(&Expr)>(expr: &Expr, f: &mut F) {
    match &expr.kind {
        ExprKind::Ident(_)
        | ExprKind::IntLit(_)
        | ExprKind::UIntLit(_)
        | ExprKind::FloatLit(_)
        | ExprKind::CharLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::SizeofType(_)
        | ExprKind::Alignof(_) => {}
        ExprKind::Call { func, args } => {
            f(func);
            for a in args { f(a); }
        }
        ExprKind::Index { expr: e, index } => { f(e); f(index); }
        ExprKind::Member { expr: e, .. } | ExprKind::PtrMember { expr: e, .. } => f(e),
        ExprKind::PostInc(e)
        | ExprKind::PostDec(e)
        | ExprKind::PreInc(e)
        | ExprKind::PreDec(e)
        | ExprKind::AddrOf(e)
        | ExprKind::Deref(e)
        | ExprKind::UnaryPlus(e)
        | ExprKind::UnaryMinus(e)
        | ExprKind::BitNot(e)
        | ExprKind::LogNot(e)
        | ExprKind::Sizeof(e) => f(e),
        ExprKind::Cast { expr: e, .. } => f(e),
        ExprKind::Binary { lhs, rhs, .. } => { f(lhs); f(rhs); }
        ExprKind::Assign { lhs, rhs, .. } => { f(lhs); f(rhs); }
        ExprKind::Conditional { cond, then_expr, else_expr } => {
            f(cond); f(then_expr); f(else_expr);
        }
        ExprKind::Comma { lhs, rhs } => { f(lhs); f(rhs); }
        ExprKind::CompoundLit { .. } => {}
        ExprKind::BuiltinCall { args, .. } => {
            for a in args {
                if let crate::ast::BuiltinArg::Expr(e) = a { f(e); }
            }
        }
        ExprKind::StmtExpr(_) => {}
        ExprKind::Assert { condition, .. } => f(condition),
        ExprKind::MacroCall { args, expanded, .. } => {
            for a in args { f(a); }
            f(expanded);
        }
    }
}

fn compute_macro_return_type(
    expr: &Expr,
    env: &TypeEnv,
    macro_returns: &HashMap<InternedStr, TypeRepr>,
) -> Option<TypeRepr> {
    match &expr.kind {
        ExprKind::Conditional { then_expr, else_expr, .. } => {
            let then_ty = compute_macro_return_type(then_expr, env, macro_returns)
                .or_else(|| existing_constraint_type(then_expr.id, env));
            let else_ty = compute_macro_return_type(else_expr, env, macro_returns)
                .or_else(|| existing_constraint_type(else_expr.id, env));
            resolve_conditional_branches(then_ty, else_ty)
        }
        ExprKind::Call { func, .. } => {
            if let ExprKind::Ident(callee_name) = &func.kind {
                if let Some(ty) = macro_returns.get(callee_name) {
                    return Some(ty.clone());
                }
            }
            existing_constraint_type(expr.id, env)
        }
        // 透過的に右側を採用 (`(a, b)` の値は `b`)
        ExprKind::Comma { rhs, .. } => {
            compute_macro_return_type(rhs, env, macro_returns)
                .or_else(|| existing_constraint_type(rhs.id, env))
        }
        // 二項演算: pointer ± integer → pointer 型を伝播する。
        // `RX_WRAPPED(prog) + N` (Add) のように lhs がマクロ呼出のとき、
        // build_macro_info 時には callee の戻り値型が未知で `void *` に
        // 落ちていた。ここで構造的に解決する。
        ExprKind::Binary { op, lhs, rhs } => {
            let lhs_ty = compute_macro_return_type(lhs, env, macro_returns)
                .or_else(|| existing_constraint_type(lhs.id, env));
            let rhs_ty = compute_macro_return_type(rhs, env, macro_returns)
                .or_else(|| existing_constraint_type(rhs.id, env));
            resolve_binary(op, lhs_ty, rhs_ty)
        }
        // キャスト式: 既存の constraint (キャスト先型) で十分
        ExprKind::Cast { .. } => existing_constraint_type(expr.id, env),
        // それ以外は build_macro_info 時に張られた制約をそのまま採用
        _ => existing_constraint_type(expr.id, env),
    }
}

/// `expr_constraints` の先頭エントリの型を返す (見つからなければ None)。
fn existing_constraint_type(
    expr_id: crate::ast::ExprId,
    env: &TypeEnv,
) -> Option<TypeRepr> {
    env.expr_constraints
        .get(&expr_id)
        .and_then(|cs| cs.first())
        .map(|c| c.ty.clone())
}

/// 二項演算の結果型を構造的に推論する:
/// - 比較・論理演算 → 既存の constraint に任せる (None を返して fallback)
/// - `pointer ± integer` → pointer 側の型
/// - `pointer - pointer` → 既存の constraint (isize 推定済) を維持
/// - それ以外 → None で fallback
fn resolve_binary(
    op: &crate::ast::BinOp,
    lhs_ty: Option<TypeRepr>,
    rhs_ty: Option<TypeRepr>,
) -> Option<TypeRepr> {
    use crate::ast::BinOp;
    match op {
        BinOp::Add | BinOp::Sub => {
            let lhs_is_ptr = lhs_ty.as_ref().is_some_and(|t| t.is_pointer_type());
            let rhs_is_ptr = rhs_ty.as_ref().is_some_and(|t| t.is_pointer_type());
            match (lhs_is_ptr, rhs_is_ptr) {
                (true, false) => lhs_ty,
                (false, true) => rhs_ty,
                _ => None, // pointer-pointer / 整数同士は既存 constraint に任せる
            }
        }
        _ => None,
    }
}

/// 三項演算 / if-else の二ブランチの型を統合する。
/// 構造的判定 (`is_void_pointer` / `is_concrete_pointer`) のみを使い、
/// 文字列 contains は使わない。
fn resolve_conditional_branches(
    then_ty: Option<TypeRepr>,
    else_ty: Option<TypeRepr>,
) -> Option<TypeRepr> {
    match (&then_ty, &else_ty) {
        (Some(t), Some(e)) => {
            if t.is_void_pointer() && e.is_concrete_pointer() {
                return else_ty;
            }
            if e.is_void_pointer() && t.is_concrete_pointer() {
                return then_ty;
            }
            // それ以外は then 側を採用 (C のセマンティクスでは双方の昇格型だが、
            // 主要ユースケース (`HEK_KEY ? : NULL`) は具体型を優先する目的で
            // 十分。両方とも具体ポインタなら then が一般的に意味のある型)
            then_ty
        }
        (Some(_), None) => then_ty,
        (None, Some(_)) => else_ty,
        (None, None) => None,
    }
}

/// `assert_(cond)` 呼び出しの後にカンマトークンを注入
///
/// C の `assert_(what)` は DEBUGGING 時に `assert(what),`（末尾カンマ付き）に展開される。
/// マクロ推論では `assert_` を展開せずに残すため、`assert_(c1) assert_(c2) expr` のように
/// カンマなしで隣接してパースエラーになる。この関数は元の意味論を再現するために
/// `assert_(...)` の後にカンマを注入する。
fn inject_comma_after_assert_underscore(
    tokens: &[Token],
    no_expand: &NoExpandSymbols,
) -> Vec<Token> {
    let assert_underscore = no_expand.assert_;

    let mut result = Vec::with_capacity(tokens.len());
    let mut i = 0;

    while i < tokens.len() {
        if matches!(tokens[i].kind, TokenKind::Ident(name) if name == assert_underscore) {
            // assert_ トークンをコピー
            result.push(tokens[i].clone());
            i += 1;

            // 空白をスキップしつつコピー
            while i < tokens.len() && matches!(tokens[i].kind, TokenKind::Space | TokenKind::Newline) {
                result.push(tokens[i].clone());
                i += 1;
            }

            // ( ... ) を括弧の深さを追跡しながらコピー
            if i < tokens.len() && matches!(tokens[i].kind, TokenKind::LParen) {
                let mut depth = 0;
                loop {
                    if i >= tokens.len() {
                        break;
                    }
                    match tokens[i].kind {
                        TokenKind::LParen => depth += 1,
                        TokenKind::RParen => {
                            depth -= 1;
                            if depth == 0 {
                                result.push(tokens[i].clone());
                                i += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    result.push(tokens[i].clone());
                    i += 1;
                }

                // RParen の後にカンマを注入（後続が式の開始の場合のみ）
                let next_significant = tokens[i..].iter()
                    .find(|t| !matches!(t.kind, TokenKind::Space | TokenKind::Newline));
                let needs_comma = next_significant
                    .is_some_and(|t| !matches!(t.kind,
                        TokenKind::Comma | TokenKind::RParen | TokenKind::Eof
                        | TokenKind::Semi));
                if needs_comma {
                    let loc = result.last().map(|t| t.loc.clone())
                        .unwrap_or_default();
                    result.push(Token::new(TokenKind::Comma, loc));
                }
            }
        } else {
            result.push(tokens[i].clone());
            i += 1;
        }
    }

    result
}

/// マクロ名がアサーションマクロかどうかを判定
pub fn detect_assert_kind(name: &str) -> Option<AssertKind> {
    match name {
        "assert" => Some(AssertKind::Assert),
        "assert_" => Some(AssertKind::AssertUnderscore),
        _ => None,
    }
}

/// AST 内の assert/assert_ 呼び出しを Assert 式に変換
///
/// パース後に呼び出し、`Call { func: Ident("assert"), args }` を
/// `Assert { kind, condition }` に変換する。
pub fn convert_assert_calls(expr: &mut Expr, interner: &StringInterner) {
    match &mut expr.kind {
        ExprKind::Call { func, args } => {
            // 子を先に処理
            convert_assert_calls(func, interner);
            for arg in args.iter_mut() {
                convert_assert_calls(arg, interner);
            }

            // assert/assert_ 呼び出しを検出
            if let ExprKind::Ident(name) = &func.kind {
                let name_str = interner.get(*name);
                if let Some(kind) = detect_assert_kind(name_str) {
                    if let Some(condition) = args.pop() {
                        expr.kind = ExprKind::Assert {
                            kind,
                            condition: Box::new(condition),
                        };
                    }
                }
            }
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            convert_assert_calls(lhs, interner);
            convert_assert_calls(rhs, interner);
        }
        ExprKind::Cast { expr: inner, .. }
        | ExprKind::PreInc(inner)
        | ExprKind::PreDec(inner)
        | ExprKind::PostInc(inner)
        | ExprKind::PostDec(inner)
        | ExprKind::AddrOf(inner)
        | ExprKind::Deref(inner)
        | ExprKind::UnaryPlus(inner)
        | ExprKind::UnaryMinus(inner)
        | ExprKind::BitNot(inner)
        | ExprKind::LogNot(inner)
        | ExprKind::Sizeof(inner) => {
            convert_assert_calls(inner, interner);
        }
        ExprKind::Index { expr: base, index } => {
            convert_assert_calls(base, interner);
            convert_assert_calls(index, interner);
        }
        ExprKind::Member { expr: base, .. } | ExprKind::PtrMember { expr: base, .. } => {
            convert_assert_calls(base, interner);
        }
        ExprKind::Conditional { cond, then_expr, else_expr } => {
            convert_assert_calls(cond, interner);
            convert_assert_calls(then_expr, interner);
            convert_assert_calls(else_expr, interner);
        }
        ExprKind::Assign { lhs, rhs, .. } => {
            convert_assert_calls(lhs, interner);
            convert_assert_calls(rhs, interner);
        }
        ExprKind::Comma { lhs, rhs } => {
            convert_assert_calls(lhs, interner);
            convert_assert_calls(rhs, interner);
        }
        ExprKind::Assert { condition, .. } => {
            convert_assert_calls(condition, interner);
        }
        ExprKind::CompoundLit { init, .. } => {
            for item in init {
                if let crate::ast::Initializer::Expr(e) = &mut item.init {
                    convert_assert_calls(e, interner);
                }
            }
        }
        ExprKind::StmtExpr(compound) => {
            for item in &mut compound.items {
                if let BlockItem::Stmt(stmt) = item {
                    convert_assert_calls_in_stmt(stmt, interner);
                }
            }
        }
        // マクロ呼び出し（引数と展開結果の両方を処理）
        ExprKind::MacroCall { args, expanded, .. } => {
            for arg in args.iter_mut() {
                convert_assert_calls(arg, interner);
            }
            convert_assert_calls(expanded, interner);
        }
        ExprKind::BuiltinCall { args, .. } => {
            for arg in args.iter_mut() {
                if let crate::ast::BuiltinArg::Expr(e) = arg {
                    convert_assert_calls(e, interner);
                }
            }
        }
        // リテラルや識別子など、再帰不要
        ExprKind::Ident(_)
        | ExprKind::IntLit(_)
        | ExprKind::UIntLit(_)
        | ExprKind::FloatLit(_)
        | ExprKind::CharLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::SizeofType(_)
        | ExprKind::Alignof(_) => {}
    }
}

/// CompoundStmt 内の assert 呼び出しを変換
///
/// inline 関数の本体などに使用。
pub fn convert_assert_calls_in_compound_stmt(compound: &mut crate::ast::CompoundStmt, interner: &StringInterner) {
    use crate::ast::BlockItem;
    for item in &mut compound.items {
        if let BlockItem::Stmt(s) = item {
            convert_assert_calls_in_stmt(s, interner);
        }
    }
}

/// Statement 内の assert 呼び出しを変換
pub fn convert_assert_calls_in_stmt(stmt: &mut crate::ast::Stmt, interner: &StringInterner) {
    use crate::ast::Stmt;
    match stmt {
        Stmt::Expr(Some(expr), _) => convert_assert_calls(expr, interner),
        Stmt::If { cond, then_stmt, else_stmt, .. } => {
            convert_assert_calls(cond, interner);
            convert_assert_calls_in_stmt(then_stmt, interner);
            if let Some(else_s) = else_stmt {
                convert_assert_calls_in_stmt(else_s, interner);
            }
        }
        Stmt::While { cond, body, .. } => {
            convert_assert_calls(cond, interner);
            convert_assert_calls_in_stmt(body, interner);
        }
        Stmt::DoWhile { body, cond, .. } => {
            convert_assert_calls_in_stmt(body, interner);
            convert_assert_calls(cond, interner);
        }
        Stmt::For { init, cond, step, body, .. } => {
            if let Some(crate::ast::ForInit::Expr(e)) = init {
                convert_assert_calls(e, interner);
            }
            if let Some(c) = cond {
                convert_assert_calls(c, interner);
            }
            if let Some(s) = step {
                convert_assert_calls(s, interner);
            }
            convert_assert_calls_in_stmt(body, interner);
        }
        Stmt::Switch { expr, body, .. } => {
            convert_assert_calls(expr, interner);
            convert_assert_calls_in_stmt(body, interner);
        }
        Stmt::Return(Some(expr), _) => convert_assert_calls(expr, interner),
        Stmt::Compound(compound) => {
            for item in &mut compound.items {
                match item {
                    BlockItem::Stmt(s) => convert_assert_calls_in_stmt(s, interner),
                    BlockItem::Decl(_) => {}
                }
            }
        }
        Stmt::Label { stmt: s, .. }
        | Stmt::Case { stmt: s, .. }
        | Stmt::Default { stmt: s, .. } => {
            convert_assert_calls_in_stmt(s, interner);
        }
        _ => {}
    }
}

/// 推論統計
#[derive(Debug, Clone, Copy)]
pub struct MacroInferStats {
    pub total: usize,
    pub confirmed: usize,
    pub unconfirmed: usize,
    /// 引数の型が unknown のマクロ数
    pub args_unknown: usize,
    /// 戻り値の型が unknown のマクロ数
    pub return_unknown: usize,
}

impl std::fmt::Display for MacroInferStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "MacroInferStats {{ total: {}, confirmed: {}, unconfirmed: {}, args_unknown: {}, return_unknown: {} }}",
            self.total, self.confirmed, self.unconfirmed, self.args_unknown, self.return_unknown
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intern::StringInterner;

    /// `topological_sort_for_resolve` は依存順 (リーフ先頭) で、同時に ready に
    /// なるマクロと循環の残りを名前順に並べる。HashMap / HashSet の反復順に
    /// 依らないことを、コンテキストを作り直しながら確かめる。
    #[test]
    fn test_topological_sort_for_resolve_is_name_ordered() {
        let mut interner = StringInterner::new();
        // intern 順と名前順をわざとずらす
        let zeta = interner.intern("zeta");
        let u_two = interner.intern("u_two");
        let loop_b = interner.intern("loop_b");
        let mid = interner.intern("mid");
        let u_late = interner.intern("u_late");
        let alpha = interner.intern("alpha");
        let loop_a = interner.intern("loop_a");
        let u_one = interner.intern("u_one");

        // (マクロ, それが使うマクロ)
        let graph: [(InternedStr, &[InternedStr]); 8] = [
            (zeta, &[]),
            (mid, &[]),
            (alpha, &[]),
            (u_one, &[alpha]),
            (u_two, &[alpha]),
            (u_late, &[alpha, zeta]),
            (loop_a, &[loop_b]),
            (loop_b, &[loop_a]),
        ];

        for _ in 0..32 {
            let mut ctx = MacroInferContext::new();
            for (name, uses) in &graph {
                let mut info = MacroInferInfo::new(*name);
                info.is_target = true;
                info.has_body = true;
                info.is_function = true;
                for used in uses.iter() {
                    info.add_use(*used);
                }
                ctx.register(info);
            }
            ctx.build_use_relations();

            let sorted = ctx.topological_sort_for_resolve(&interner);
            let names: Vec<&str> = sorted.iter().map(|n| interner.get(*n)).collect();
            assert_eq!(
                names,
                // リーフ (名前順) → alpha で ready になる 2 つ (名前順) →
                // zeta を待っていた u_late → 循環の残り (名前順)
                ["alpha", "mid", "zeta", "u_one", "u_two", "u_late", "loop_a", "loop_b"],
            );
        }
    }

    #[test]
    fn test_macro_infer_info_new() {
        let mut interner = StringInterner::new();
        let name = interner.intern("MY_MACRO");

        let info = MacroInferInfo::new(name);

        assert_eq!(info.name, name);
        assert!(!info.is_target);
        assert!(!info.is_thx_dependent);
        assert!(!info.has_token_pasting);
        assert!(info.uses.is_empty());
        assert!(info.used_by.is_empty());
        assert!(!info.is_parseable());
        assert_eq!(info.args_infer_status, InferStatus::Pending);
        assert_eq!(info.return_infer_status, InferStatus::Pending);
    }

    #[test]
    fn test_macro_infer_context_register() {
        let mut interner = StringInterner::new();
        let name = interner.intern("FOO");

        let mut ctx = MacroInferContext::new();
        let info = MacroInferInfo::new(name);
        ctx.register(info);

        assert!(ctx.get(name).is_some());
        assert_eq!(ctx.macros.len(), 1);
    }

    #[test]
    fn test_build_use_relations() {
        let mut interner = StringInterner::new();
        let foo = interner.intern("FOO");
        let bar = interner.intern("BAR");
        let baz = interner.intern("BAZ");

        let mut ctx = MacroInferContext::new();

        // FOO uses BAR
        let mut foo_info = MacroInferInfo::new(foo);
        foo_info.add_use(bar);
        ctx.register(foo_info);

        // BAR uses BAZ
        let mut bar_info = MacroInferInfo::new(bar);
        bar_info.add_use(baz);
        ctx.register(bar_info);

        // BAZ is standalone
        let baz_info = MacroInferInfo::new(baz);
        ctx.register(baz_info);

        // Build relations
        ctx.build_use_relations();

        // BAR should be used_by FOO
        assert!(ctx.get(bar).unwrap().used_by.contains(&foo));
        // BAZ should be used_by BAR
        assert!(ctx.get(baz).unwrap().used_by.contains(&bar));
    }

    #[test]
    fn test_inference_candidates() {
        let mut interner = StringInterner::new();
        let foo = interner.intern("FOO");
        let bar = interner.intern("BAR");
        let baz = interner.intern("BAZ");

        let mut ctx = MacroInferContext::new();

        // FOO uses BAR
        let mut foo_info = MacroInferInfo::new(foo);
        foo_info.add_use(bar);
        ctx.register(foo_info);

        // BAR uses BAZ
        let mut bar_info = MacroInferInfo::new(bar);
        bar_info.add_use(baz);
        ctx.register(bar_info);

        // BAZ is standalone (confirmed)
        let mut baz_info = MacroInferInfo::new(baz);
        baz_info.args_infer_status = InferStatus::TypeComplete;
        baz_info.return_infer_status = InferStatus::TypeComplete;
        ctx.register(baz_info);

        ctx.classify_initial();

        // Initially, only BAZ is confirmed
        assert!(ctx.confirmed.contains(&baz));
        assert!(ctx.unconfirmed.contains(&foo));
        assert!(ctx.unconfirmed.contains(&bar));

        // Candidates: BAR (uses BAZ which is confirmed)
        let candidates = ctx.get_inference_candidates();
        assert_eq!(candidates, vec![bar]);

        // After confirming BAR
        ctx.mark_confirmed(bar);
        let candidates = ctx.get_inference_candidates();
        assert_eq!(candidates, vec![foo]);
    }

    #[test]
    fn test_no_expand_symbols_new() {
        let mut interner = StringInterner::new();
        let symbols = NoExpandSymbols::new(&mut interner);

        assert_eq!(interner.get(symbols.assert), "assert");
        assert_eq!(interner.get(symbols.assert_), "assert_");
    }

    #[test]
    fn test_no_expand_symbols_iter() {
        let mut interner = StringInterner::new();
        let symbols = NoExpandSymbols::new(&mut interner);

        let syms: Vec<_> = symbols.iter().collect();
        assert_eq!(syms.len(), 2);
        assert!(syms.contains(&symbols.assert));
        assert!(syms.contains(&symbols.assert_));
    }

    #[test]
    fn test_explicit_expand_symbols_new() {
        let mut interner = StringInterner::new();
        let symbols = ExplicitExpandSymbols::new(&mut interner);

        assert_eq!(interner.get(symbols.sv_any), "SvANY");
        assert_eq!(interner.get(symbols.sv_flags), "SvFLAGS");
        assert_eq!(interner.get(symbols.expect), "EXPECT");
        assert_eq!(interner.get(symbols.likely), "LIKELY");
        assert_eq!(interner.get(symbols.unlikely), "UNLIKELY");
        assert_eq!(interner.get(symbols.cbool), "cBOOL");
        assert_eq!(interner.get(symbols.assert_underscore_), "__ASSERT_");
        assert_eq!(interner.get(symbols.str_with_len), "STR_WITH_LEN");
        assert_eq!(interner.get(symbols.assert_not_rok), "assert_not_ROK");
        assert_eq!(interner.get(symbols.assert_not_glob), "assert_not_glob");
        assert_eq!(interner.get(symbols.mutable_ptr), "MUTABLE_PTR");
    }

    #[test]
    fn test_explicit_expand_symbols_iter() {
        let mut interner = StringInterner::new();
        let symbols = ExplicitExpandSymbols::new(&mut interner);

        let syms: Vec<_> = symbols.iter().collect();
        assert_eq!(syms.len(), 14);
        assert!(syms.contains(&symbols.assert_is_literal));
        assert!(syms.contains(&symbols.sv_any));
        assert!(syms.contains(&symbols.sv_flags));
        assert!(syms.contains(&symbols.cv_flags));
        assert!(syms.contains(&symbols.hek_flags));
        assert!(syms.contains(&symbols.expect));
        assert!(syms.contains(&symbols.likely));
        assert!(syms.contains(&symbols.unlikely));
        assert!(syms.contains(&symbols.cbool));
        assert!(syms.contains(&symbols.assert_underscore_));
        assert!(syms.contains(&symbols.str_with_len));
        assert!(syms.contains(&symbols.assert_not_rok));
        assert!(syms.contains(&symbols.assert_not_glob));
        // MUTABLE_PTR は明示展開しない (iter のコメント参照):
        // インライン展開すると外側キャストの逆伝播で MUTABLE_SV 系の
        // パラメータ型が誤って狭まるため、呼び出しとして保存する。
        assert!(!syms.contains(&symbols.mutable_ptr));
    }
}
