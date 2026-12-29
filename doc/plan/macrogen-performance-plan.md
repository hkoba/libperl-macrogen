# macrogen 高速化計画

- 作成: 2026-12-29
- 対象: libperl-macrogen 0.1.16 (`7e9a1f6`)
- 状態: **Step 0 を実装・検証済み**（2026-12-29、ブランチ `perf-step0-determinism`。
  結果は §4 Step 0 の「実施結果」）。判断 1 は (a) に決定。判断 2〜4 は
  未決で、Step 1 と Step 4 はその承認を得てから着手する
  （Signature Approval Rule）。

## 1. 結論

統合テスト (`~/blob/libperl-rs/libperl-rs-build.zsh` = libperl-sys の
クリーンビルド、`RUSTFLAGS='-D warnings'`) は現状 **約 65 秒**。このうち
macrogen が原因の部分は 3 つある。

| 原因 | 現状 | 対策後（試作で実測） |
|---|---|---|
| build.rs 内での macrogen 実行（opt-level 0） | 16〜23 秒 | 5.4 秒 |
| macrogen の依存 `ureq` / `clap` が引き込むクレートのコンパイル | クリティカルパス上で約 14 秒 | 0 秒 |
| macrogen 本体のコンパイル | 約 6 秒 | 変わらず |

対策一式を使い捨ての試作で当てたところ、統合テスト相当のクリーンビルドは
**64.6 秒 → 38.5 秒** になり、`-D warnings` で成功した。生成された
`macro_bindings.rs` は、下記の決定性修正を有効にすると現行とバイト一致した。

実行時間の大半は、コード生成 (Phase 3) が **関数 1 個ごとに不変なデータを
作り直している** ことによる無駄で、アルゴリズムやパイプライン構成を変える
必要はない。生成物を 1 バイトも変えない小さな変更 3 つで、macrogen の実行は
17.5 秒 → 5.5 秒（デバッグビルド）になる。

計画外の発見が 1 つある。**現行の出力は実行ごとに揺れる**（30 回中 8 回が
別の出力。差はコメントアウトされたコード 4 行のみ）。高速化の検証は
「生成物のバイト一致」に頼るので、これを最初に直す。

試作による確認はすべてホストの perl 5.42.3 (threaded) で行った。他の版と
non-threaded は未確認で、各ステップのゲート（§5）で確かめる。

## 2. 目的と制約

- 目的: macrogen の実行時間（とくに下流 build.rs 内 = opt-level 0 での実行）
  と、統合テスト全体の所要時間を短くする。
- 制約: 統合テスト `~/blob/libperl-rs/libperl-rs-build.zsh` が通り続けること。
- 方針: **生成物を変えない変更を優先する**。生成物が変わる変更は、差分を
  レビューした上で別コミット・別判断にする。

## 3. 計測結果

### 3.1 計測条件

- Fedora 44 / rustc 1.100.1 / perl 5.42.3 (threaded) / Intel i5-10210U
  (4 コア 8 スレッド、ノート PC) / RAM 31GB
- macrogen 単体: `libperl-macrogen samples/xs-wrapper.h --auto --gen-rust
  --bindings samples/bindings.rs`（出力 34,864 行）
- 統合テスト: `libperl-rs` (master) を `tmp/` に複製し、スクリプトと同じ
  コマンド（`cargo update` → `cargo build`、パスパッチ、`-D warnings`）を
  別の target ディレクトリで実行した。実物のスクリプトは走らせていない
  （`cargo clean` が libperl-rs の target 16GB を消し、`cargo update` が
  `Cargo.lock` を書き換えるため）。
- `perf` はこの環境では使えない（`perf_event_open` が拒否される）ので、
  **valgrind callgrind の命令数 (Ir)** を主指標にした。
- **壁時計時間は CPU の温度状態で 2〜3 割ぶれる**（同じバイナリで 17〜31 秒）。
  秒数は同一セッションで交互に実行した値で比べ、判断は命令数で行う。

### 3.2 統合テスト全体の内訳（現状 64.6 秒）

| 区間 | 開始→終了 | 所要 |
|---|---|---|
| 依存クレートのコンパイル | 0 → 25.5 秒 | 25.5 秒 |
| libperl-macrogen 本体のコンパイル | 25.5 → 31.8 秒 | 6.4 秒 |
| libperl-sys の build script のコンパイル | 31.8 → 34.0 秒 | 2.2 秒 |
| libperl-sys の build script の実行 | 34.0 → 60.2 秒 | 26.2 秒 |
| libperl-sys 本体のコンパイル | 60.2 → 64.6 秒 | 4.4 秒 |

コンパイル対象は 114 クレート、CPU 時間は 192 秒。

build script 実行の内訳（複製側の build.rs にタイマーを入れた 3 回分の幅）:

| 処理 | 所要 |
|---|---|
| bindgen（生成 + 書き出し + パッチ） | 4.1〜6.6 秒 |
| macrogen 推論まで (Phase 1+2) | 3.3〜3.6 秒 |
| **macrogen コード生成 (Phase 3)** | **12.4〜19.7 秒** |
| sigdb.rs + thx_bindings.rs 生成（libperl-sys 側） | 1.0〜2.4 秒 |

### 3.3 macrogen 実行時間の内訳

| ビルド | 実行時間 | 命令数 |
|---|---|---|
| デバッグ (opt-level 0、build.rs 内と同条件) | 17〜21 秒 | 1029 億 |
| リリース | 4.1〜5.6 秒 | 218 億 |

デバッグビルドの命令数の内訳（全体 = 100%）:

| 処理 | 割合 |
|---|---|
| **コード生成 (Phase 3)** | **80.3%** |
| 　`RustCodegen::new` の `build_field_type_map` | 49.0% |
| 　`with_fields_dict` のマージ | 9.1% |
| 　上記マップの解放 | 3.4% |
| 　試行生成 (`precompute_macro_generability`) の正味 | 7.2% |
| 　本番のマクロ生成の正味 | 7.5% |
| 　inline 関数生成の正味 | 2.8% |
| **推論まで (Phase 1+2)** | **19.5%** |
| 　プリプロセス + パース | 11.3% |
| 　`analyze_all_macros` | 3.5% |
| 　bindings.rs の syn パース | 3.0% |
| 　apidoc JSON の読み込み | 0.5% |

`RustCodegen` は関数 1 個ごとに新しく作られ（1 回の実行で約 4,000 個）、
そのたびに bindings.rs の全 struct フィールドから
`HashMap<String, UnifiedType>` を組み立て、`FieldsDict` の全メンバーを
マージし、使い終わると捨てている。`BindingsInfo` と `bool_return_macros`
も毎回 clone している。**命令数の 62% がこの作り直しと解放**で、String
キーの SipHash だけで全体の 31% を占める（opt-level 0 ではハッシュ計算が
とくに遅い）。

残りの生成処理では `normalize_parens` が重い（全体の 11.3%）。1 回の呼び出しで
「syn::Expr → 文字列 → `syn::parse_str` で再パース → 括弧の付け直し →
`quote!` で関数に包む → `syn::parse2::<File>` でもう一度パース →
prettyplease → 本体の切り出し」と、文字列と syn の間を往復している。
呼び出し 15,372 回のうち 77% は過去と同じ入力で、53% は単なる識別子
（`sv` など）だった。

なお `parse_macro_body` の clone 問題（`parse-macro-optimization-plan.md`）は
解消済みで、typedef 集合の clone や `MacroDef` の clone は現在 0.5% 未満。

### 3.4 依存クレートの影響

macrogen の `[build-dependencies]` にある `ureq` は、`LIBPERL_APIDOC_URL`
を指定したときのダウンロードにしか使われないが、rustls / ring / url /
ICU 系など 45 クレートを引き込み、macrogen 本体のコンパイル開始を 25.5 秒
地点まで遅らせている（`ureq` が無ければ 16.0 秒地点）。`clap` は CLI
バイナリ専用だがライブラリの必須依存に
なっており、`clap_derive` が syn 3 に `full` 機能を要求するため、
`serde_derive` → `serde` → macrogen という経路も遅くなる（syn 3 の
コンパイルが 10.3 秒 → 4.9 秒に縮む）。

| 構成 | クレート数 | CPU 時間 | build script 実行の開始 | 全体 |
|---|---|---|---|---|
| 現状 | 114 | 192 秒 | 34.0 秒 | 64.6 秒 |
| `ureq` を外す | 69 | 145 秒 | 25.7 秒 | 57.1 秒 |
| `ureq` と `clap` を外す | 56 | 122 秒 | 20.4 秒 | 45.5 秒 |

「全体」は各 1 回の計測で、build script の実行時間のぶれ（21.6〜27.7 秒）を
含む。ぶれの影響を受けにくいのは「build script 実行の開始」の列で、
**13.6 秒の前倒し**になる。

### 3.5 試作による裏付け

リポジトリの複製（`tmp/perf-plan/`、追跡ファイルは未変更）に小さな変更を
重ね、同じ入力で比べた。すべて生成物は現行とバイト一致（§3.6 の決定性修正を
入れた状態で、現行の多数派の出力と一致）。

| 構成 | 命令数（デバッグ） | 実行時間（デバッグ） |
|---|---|---|
| 現状 | 1029 億 (100%) | 17.5 秒 |
| ① コンテキスト共有 | 386 億 (37.6%) | 7.9 秒 |
| ① + ② `normalize_parens` のメモ化 | 317 億 (30.8%) | 6.3 秒 |
| ① + ② + ③ マクロ生成の一本化 | 287 億 (27.9%) | 5.5 秒 |

「現状」の命令数は **実行ごとに数 % 動く**（Step 0 の計測で判明。同等の
コードで 1029 億と 1071 億）。`build_field_type_map` は型が衝突した名前を
`HashSet` に記録するが、空の集合への `contains` はハッシュ計算を省くので、
最初の衝突が struct の反復順の何番目で見つかるかで SipHash の回数が変わる。
この関数は関数 1 個ごとに呼ばれるため、全体で 30〜40 億命令の差になる。
①以降は表の構築が 1 回になるので、この揺れは残らない見込み。数 % の差を
比べるときは、合計ではなく関数ごとの inclusive 値を使う。

リリースビルドでは、交互に 3 回ずつ実行して 5.0〜5.6 秒 → 1.6〜2.4 秒。

①〜③ に依存の整理を加えた複製を libperl-sys の複製に当てたクリーンビルド
（統合テスト相当）は **38.5 秒**で成功した。build script の実行は 12.3 秒
（bindgen 4.7 秒、macrogen 推論 3.6 秒、**macrogen 生成 1.8 秒**、
sigdb + thx 1.3 秒）。`macro_bindings.rs` は、決定性修正を有効にした
再実行 3 回とも現行ビルドの出力とバイト一致した（無効のままの初回は、
§3.6 の揺れる 4 行だけが違った）。

①〜③ 適用後の命令数の内訳（287 億 = 100%。包含関係があるので合計は
100% にならない）:

| 処理 | 割合 |
|---|---|
| プリプロセス + パース | 40.4% |
| 　マクロ展開（うち展開禁止集合の継承 11.3%） | 18.5% |
| 　ディレクティブ処理（うち偽分岐のスキップ 7.3%） | 14.1% |
| 　字句解析（行継続チェック 6.8%、1 バイト前進 6.2%、ブロックコメント 5.4%） | 13.5% |
| マクロ生成 | 20.9% |
| `normalize_parens`（メモ化後の残り。マクロ生成と inline 生成の内数） | 15.6% |
| `analyze_all_macros` | 12.7% |
| `InternedStr` キーの SipHash（各処理の内数） | 10.7% |
| bindings.rs の syn パース | 10.6% |

ここまで来ると Phase 1 (プリプロセッサ) が最大になる。

### 3.6 発見: 生成物が実行ごとに揺れる

無改造の 0.1.16 を同じ入力で 30 回実行すると、出力は 2 通りに分かれた
（22 回と 8 回）。差は `AMT_AMAGIC` / `AMT_AMAGIC_on` / `AMT_AMAGIC_off`
の **コメントアウトされたコード 4 行だけ**で、コンパイルされるコードは
同じ。統合ビルドの `macro_bindings.rs` でも同じ揺れを確認した。

```text
多数派: //         (*amt).flags as u32 & AMTf_AMAGIC
少数派: //         (*amt).flags & AMTf_AMAGIC as u64
```

原因は `RustCodegen::with_fields_dict`。`FieldsDict::iter_struct_defs()`
（`HashMap`、反復順は実行ごとに変わる）を回し、「まだ無いフィールド名は
最初に見つけた struct の型で登録する」先勝ち方式になっている。`flags` は
bindings.rs 側で型が衝突して逆引き表から外れているため、たまたま先に来た
struct の `flags` の型で埋まる。`FieldsDict` で `flags` を持つ struct は
3 つある。

| struct | `flags` の型 |
|---|---|
| `am_table` | `U8` |
| `am_table_short` | `U8` |
| `clone_params` | `UV` |

3 つのうち 2 つが `U8` なので、`U8` になるのは 3 回に 2 回（観測は 30 回中
22 回）。`AMT_AMAGIC(amt)` の `amt` は `struct am_table` を指すので、多数派の
方が正しい型を引いている。

`FieldsDict` から埋まる名前は 68 個で、そのうち 15 個は候補の型が割れている
（`flags` のほか `align_me count data end next prev pv refcount start
subcoffset sublen suboffset sv_any val`）。`flags` 以外は現状の入力では
出力に現れていないだけで、同じ仕組みで揺れ得る。

同じ種類の問題（`HashMap` の反復順が結果に届く）は、Step 0 の点検で
Phase 1 / Phase 2 にも見つかった。いずれも今の入力では生成物に出ていない。
一覧は §4 Step 0 の「実施結果」。

### 3.7 副次的な発見

- `precompute_macro_generability` の判定は `codegen_errors` を見ていない。
  `PERLIO_FUNCS_CAST` と `SSNEWa` は「生成可能」と予測されるが、本番では
  `[CODEGEN_ERROR]` としてコメントアウトされる。これらを呼ぶ inline 関数が
  あればカスケード降格されずにコンパイルエラーになる（現状は該当なし）。
  高速化とは別件として issue にするのがよい。
- libperl-sys の build.rs は出力先に `File` をそのまま渡しており、
  `writeln!` のたびに write システムコールが出る。`InferredPipeline::generate`
  の中で `BufWriter` に包めば解消する（効果は小さい。未計測）。
- **相互再帰するマクロの展開結果が gcc と違う**。展開の順序にも依存する。

  ```c
  #define A B
  #define B A
  int first = A;    /* gcc: A   macrogen: A */
  int second = B;   /* gcc: B   macrogen: A */
  ```

  原因: `expand_tokens` はマクロ本体のトークンを `clone()` するので、
  展開結果のトークンは定義時の `TokenId` を持ち続ける。
  `mark_expanded_with_registry` はその ID に展開禁止集合を書き足すため、
  集合が展開をまたいで溜まり、別の場所での展開まで止めてしまう。
  展開のたびに新しい ID を振る試作では gcc と同じ結果になった。
  ホストの perl 5.42.3 では、この試作を入れても生成物はバイト一致した
  （＝現状の出力には影響していない）。高速化とは別件として issue にする。
  Step 5 の進め方には関係する（後述）。

  0.1.16 までは、関数マクロの実引数を `HashMap` の反復順で事前展開していた
  ので、この蓄積と組み合わさって **展開結果が実行ごとに変わる** 入力があった
  （Step 0 で順序を固定した。gcc との不一致は残る）。

  ```c
  #define foo bar
  #define bar (foo + 1)
  #define M(a, b) a, b
  int v[] = { M(bar, foo) };
  /* gcc:          (bar + 1), (foo + 1)
     0.1.16:       (bar + 1), bar          … 30 回中 17 回
                   (foo + 1), (foo + 1)    … 30 回中 13 回
     Step 0 以後:  (bar + 1), bar          … 常に */
  ```

## 4. ステップ

Step 0〜4 が本体で、試作で効果と安全性を確認済み。Step 5〜6 は残りの
1.5〜2 秒を狙う追加分で、Step 4 までの結果を見てから要否を決める。

### Step 0: 決定性の確保と検証の土台

1. `with_fields_dict` のマージを **struct 名の文字列順** で行う。
   試作ではこれで 46 回中 46 回が同じ出力になり、現行の多数派
   （30 回中 22 回の方）とバイト一致した。統合ビルドの
   `macro_bindings.rs` でも 3 回とも現行の多数派と一致した。
2. `HashMap` / `HashSet` の反復順が出力に届く箇所が他に無いか、Phase 2 と
   Phase 3 を点検する（今回の 30 回では 2 通りしか出ていないので、
   あっても稀）。
3. 決定性の確認をゲートに加える（同じ入力で 10 回生成して md5 が 1 種類）。
4. この状態で全 leg の基準出力を採る:
   `scripts/multi-perl.tcl --all` の `tmp/multi-perl/out/<leg>/macro_bindings.rs`
   を退避し、以後のステップの比較対象にする。

#### 実施結果（2026-12-29）

判断 1 は (a)。`with_fields_dict` を struct 名順にしたうえで、全ソースを
点検した（Phase 3 は直接、Phase 1 / Phase 2 は 3 つに分けて全ファイル）。
反復順が結果に届く箇所は下表のとおりで、すべて順序を固定した。**今の入力で
生成物に出ていたのは 1 行目だけ**で、他は条件が揃ったときにだけ表面化する。

| Phase | 箇所 | 反復順で決まっていたもの | 固定後の順序 |
|---|---|---|---|
| 3 | `with_fields_dict` | 型が割れるフィールド名の型（§3.6） | struct 名順の先勝ち |
| 3 | bitfield setter の引数型（struct 不明時） | 同名 getter が複数あるときの型 | struct 名順で先頭 |
| 3 | `substitute_type_params` | 型パラメータ名の置換を当てる順 | パラメータ名順 |
| 1 | `prescan_args` | 実引数を事前展開する順（§3.7 の例） | 仮引数の宣言順 |
| 1 | predefined マクロ（`to_pp_config`） | `#define` する順 = 名前の intern 順 | 名前順 |
| 2 | bindings.rs / apidoc の名前の intern（6 か所） | `InternedStr` の大小 → 型推論の確定順 | 名前順に intern |
| 2 | `analyze_all_macros` の Step 1 | マクロ本体を解析する順 | マクロ名順 |
| 2 | `topological_sort_for_resolve` | 同順位と循環の残りの順 → 戻り値型・const・bool の伝播 | 名前順 |
| 2 | `get_typedef_for_struct` | typedef が複数ある struct の代表名 | 最初に intern された名前 |
| 2 | `compute_consistent_type` | 返す `TypeRepr` の出どころ | struct 名順で最初 |
| 2 | 共通フィールドマクロの登録 | 同じフィールドを持つマクロの後勝ち | マクロ名順 |

どれも「現行コードが出し得る結果の 1 つに固定する」変更で、新しい挙動は
足していない。生成物に関係しない範囲では、次の 2 つも直した。

- 警告の並び（apidoc パッチの MISS、pair-return の一覧）を名前順にした。
  `cargo_warning` は stdout にも出すので、`-o` 無しの CLI では生成物の前に
  混ざる。
- predefined マクロの `#define` が失敗したとき、残りを黙って捨てていた。
  打ち切る挙動はそのままで、`[predefined]` の警告を stderr に出すようにした
  （ホストでは発生しない）。

検証（ホストの perl 5.42.3 threaded）:

- 10 回生成して出力は 1 種類。修正前の多数派とバイト一致した。stderr も
  10 回とも一致した。
- intern 順（ID の割り当て）を指紋にして比べると、修正前は 6 回の実行で
  6 通り、修正後は 6 回とも同じだった（一時的な計測コードで確認）。
- `cargo test` は全件成功（golden 回帰を含む）。追加した回帰テスト 5 本は、
  対応する修正を外すと失敗する。
- スモーク検査に `deterministic` を追加した（同じ入力から再生成してバイト
  比較。回数は `--rerun N`）。修正前のバイナリでは FAIL し、修正後は PASS。
- 統合テスト相当（隔離した複製でのクリーンビルド、`-D warnings`）は成功。
  `macro_bindings.rs` は、`with_fields_dict` だけを直した時点とバイト一致した
  （= 追加の修正は生成物を変えていない）。libperl-rs 0.4.11 の複製を
  取り直して最終のソースでも実行し、同じ結果を得た。

ホストでは、`topological_sort_for_resolve` の対象は 3,535 マクロで、循環の
残りは 0 個だった。

命令数（デバッグ、callgrind、`8d09bf4` で計測）への影響は、手を入れた関数の
合計で **+8 億（+0.8%）**。

| 関数 | 前 | 後 | 理由 |
|---|---|---|---|
| `with_fields_dict` | 93.5 億 | 104.1 億 | struct 125 個の並べ替えが関数 1 個ごとに走る。Step 1 で表の構築が 1 回になれば消える |
| `topological_sort_for_resolve` | 7.0 億 | 1.8 億 | 残りの判定を `Vec::contains` から集合に変えた |
| `analyze_all_macros` | 36.2 億 | 37.6 億 | マクロ定義の並べ替え |
| `prescan_args` | 7.3 億 | 8.5 億 | 仮引数ごとの引き直し |

合計は 1029 億 → 1071 億と 42 億増えて見えるが、うち 34 億は手を入れて
いない `build_field_type_map` の実行ごとの揺れ（§3.5）。

全 leg（`scripts/multi-perl.tcl --all --rerun 2`）:

- 26 leg すべてでスモーク OK。検査項目ごとの判定（PASS / XFAIL）は、
  2026-12-26 の実行（0.1.16 のリリース直前）と全 leg で同じだった。
- `deterministic`（2 回再生成してバイト比較）は 26 leg とも PASS。
  `[predefined]` の警告はどの leg でも出ていない。
- `with_fields_dict` だけを直したソースでも全 leg を回した。26 leg とも、
  出力は Step 0 全体のものとバイト一致した。追加の順序固定は、どの版の
  Perl でも生成物を変えていない。
- 基準出力を `tmp/perf-plan/baseline-step0-8d09bf4/` に退避した（git 管理外。
  leg ごとの md5 は同ディレクトリの `MD5SUMS`。`8d09bf4` で
  `scripts/multi-perl.tcl --all` を回せば作り直せる）。Step 1 以降は、全 leg で
  これとのバイト一致を確認する。
- 基準を採った後、`prescan_args` に手直しを 1 つ入れた（仮引数名が重複する
  不正な定義でも、各引数を 1 度だけ展開する）。全 leg を回し直し、26 leg とも
  基準とバイト一致した。

下流ビルド（`scripts/multi-perl.tcl --downstream --libperl-rs <ローカルの
checkout>`、libperl-rs 0.4.11）:

- 代表 6 leg（5.30 / 5.36 / 5.42 の両モード）で、libperl-sys のビルドが
  警告・エラー無しで通った。
- 上の手直しの後に同じ 6 leg をビルドし直すと、`macro_bindings.rs` は
  6 leg とも 1 回目とバイト一致した（build.rs 経由の生成も決定的）。
- 生成物は `tmp/perf-plan/baseline-step0-8d09bf4/downstream/` に退避した。

直していないもの:

- `--apidoc-to-json` の key 順と、デバッグ出力の行順（§9）。
- 相互再帰するマクロの展開結果が gcc と違う件（§3.7）。順序を固定したので
  結果は毎回同じになったが、不一致そのものは残っている。

#### 2 つの直し方（§7 判断 1）

名前だけの逆引き表は、メンバーアクセスの struct を特定できないときの
フォールバックで使われる（`amt` の型が不明な `(amt)->flags` など）。
表は 2 段階で作られる。

1. bindings.rs から (`build_field_type_map`): その名前を持つ **全 struct で
   型が一致するときだけ** 登録する。`flags` は bindings.rs でも型が割れる
   ので登録されない。
2. `FieldsDict` から (`with_fields_dict`): まだ無い名前を **先勝ち** で埋める。
   1. で意図して外した `flags` も、ここで埋め直される。

直し方は 2 つある。

- **(a) struct 名順の先勝ち**: 2. の「先勝ち」は残し、順序だけ固定する。
- **(b) 型が割れる名前は登録しない**: 2. も 1. と同じ方針にそろえる。
  型が割れる 15 個は表に入らず、型不明として扱われる。

ホストの perl で (a) と (b) の出力が違うのは、次の 2 つの式（3 行）だけ。

| C の式 | 正しい型 | 現行 | (a) | (b) |
|---|---|---|---|---|
| `(amt)->flags \|= AMTf_AMAGIC`（`AMT_AMAGIC_on` / `_off`） | `U8` | 3 回に 2 回 `as u8`、1 回 `as u64` | `as u8` | キャスト無し |
| `cx->blk_loop.state_u.lazysv.end = NULL`（`Perl_cx_poploop`） | `SV *` | `= 0` | `= 0` | `= std::ptr::null_mut()` |

`end` の候補は `reg_code_block` の `STRLEN` と `regexp_paren_pair` の
`ssize_t` で、どちらも整数なので、現行と (a) は `NULL` を `0` と出す。
本来の `lazysv` は無名 struct で、候補に入っていない。

(a) は `flags` で当たり `end` で外れ、(b) はその逆になる。名前だけで型を
決めるのは推測なので、どちらの規則でも外れは残る。どちらの式もコメント
アウトされた関数の中にあり、ホストの perl ではコンパイルされるコードに
差は無い。

- (a) は現行コードが出し得る出力の 1 つに固定するだけで、挙動を変えない。
  `am_table` が名前順で先頭に来るので、`flags` は現行の多数派と同じになる。
- (b) は方針として筋が通るが、挙動の変更になる。ホスト以外の版で
  コンパイルされるコードが変わるかどうかは確かめていない。

Step 0 では (a) を入れる。(b) は全 leg の差分を見てから、別のコミットで
入れるかどうかを決める。根本的には struct を特定できる範囲を広げるのが
筋で（`lazysv` の正しい型は bindings.rs の
`block_loop__bindgen_ty_2__bindgen_ty_4` にある）、これも別 issue にする。

### Step 1: codegen コンテキストの共有

- 内容: フィールド名 → 型の逆引き表を 1 回だけ組み立て、`RustCodegen` には
  参照で渡す。`BindingsInfo` と `bool_return_macros` も clone せず参照にする。
  試行生成は「bindings のみ」の層、本番は「マージ済み」の層を引き、現行と
  同じ使い分けを保つ。
- 効果: 命令数 −62%、デバッグ実行 17.5 → 7.9 秒（試作の実測）。
- リスク: 低。ロジックの移動だけで、表の中身は変わらない。
- シグネチャ案（承認事項）:

  ```rust
  // 新モジュール src/field_type_map.rs

  /// フィールド名 → 型の逆引き表（struct を特定できないメンバーアクセスの
  /// フォールバック用）。2 層を持つ。
  ///   - bindings のみ: bindings.rs の struct フィールドと bitfield getter。
  ///     その名前を持つ全 struct で型が一致するものだけ
  ///     （現 build_field_type_map と同じ規則）
  ///   - マージ済み: 上に FieldsDict の struct メンバーを struct 名順の
  ///     先勝ちで足したもの（現 with_fields_dict のマージと同じ規則）
  pub struct FieldTypeMap { /* 2 つの HashMap<String, UnifiedType> */ }

  impl FieldTypeMap {
      /// 両方の層を 1 回で組み立てる
      pub fn build(
          rust_decl_dict: Option<&RustDeclDict>,
          fields_dict: &FieldsDict,
          interner: &StringInterner,
      ) -> Self;
      // 層を引くアクセサは crate 内部に留める（Step 3 で片方を消すため）
      pub(crate) fn get_bindings_only(&self, field_name: &str) -> Option<&UnifiedType>;
      pub(crate) fn get_merged(&self, field_name: &str) -> Option<&UnifiedType>;
  }

  impl<'a> RustCodegen<'a> {
      pub fn new(
          interner: &'a StringInterner,
          enum_dict: &'a EnumDict,
          macro_ctx: &'a MacroInferContext,
          bindings_info: &'a BindingsInfo,       // 所有 → 参照
          known_symbols: &'a KnownSymbols,
          rust_decl_dict: Option<&'a RustDeclDict>,
          inline_fn_dict: Option<&'a InlineFnDict>,
          field_types: &'a FieldTypeMap,         // 追加
      ) -> Self;
      /// シグネチャは今のまま。表のマージをやめ、引く層を「マージ済み」に
      /// 切り替えるだけにする（呼ばなければ「bindings のみ」の層を引く）
      pub fn with_fields_dict(self, dict: &'a FieldsDict) -> Self;
      pub fn with_bool_return(self, is_bool: bool, bool_macros: &'a HashSet<InternedStr>) -> Self;
  }
  ```

  `RustCodegen` は `lib.rs` から公開されているので、これは公開 API の
  変更になる。libperl-sys は `Pipeline` API しか使っていない。

  層を 1 つの型にまとめるのは、Step 3 で「bindings のみ」の層が要らなく
  なったときに、公開シグネチャを変えずに中身だけ消せるようにするため
  （`FieldTypeMap` を層ごとに別の値にして `with_fields_dict` に 2 つ目の
  引数を足す案だと、Step 3 でシグネチャをもう一度変えることになる）。
- 表を組み立てる場所（承認事項）: 逆引き表は Phase 2 の産物
  (`RustDeclDict` と `FieldsDict`) だけから決まる。
  - **(A) Phase 2 に置く（推奨）**: `run_inference_with_preprocessor` の
    最後で `FieldTypeMap::build` を呼び、`InferResult` に持たせる。
    Pass Separation Rule（Phase 3 は `InferResult` を読むだけ）に沿う。

    ```rust
    pub struct InferResult {
        // ...既存のフィールド...
        /// フィールド名 → 型の逆引き表
        pub field_types: FieldTypeMap,
    }
    ```
  - (B) `CodegenDriver::generate()` の冒頭で作る: `InferResult` は変えない。
    変更は最小だが、表の構築（解析）が Phase 3 に残る。
- 併せて `InferredPipeline::generate` の出力を `BufWriter` で包む。
- 更新する文書: `doc/architecture-rust-codegen.md`（`RustCodegen` の
  構築と `BindingsInfo` の節）、`doc/architecture-overview.md`。

### Step 2: `normalize_parens` のメモ化

- 内容: `normalize_parens` は入力文字列だけで結果が決まる。結果を
  `HashMap<String, String>` に覚えて再利用する。保持場所は共有コンテキスト
  （thread_local は使わない）。加えて、入力が単なる識別子ならそのまま返す。
  識別子の入力 8,090 回すべてで結果が入力と同じであることを確認済み。
- 効果: Step 1 後から命令数 −18%、デバッグ実行 7.9 → 6.3 秒。
- リスク: 低。同じ入力に同じ結果を返すだけなので、生成物は変わらない。

### Step 3: マクロ生成の一本化

- 現状: `precompute_macro_generability` が全マクロを **設定を減らした状態で
  試しに生成**し、成否だけを使って結果は捨てる。その後 `generate_macros`
  が本番設定でもう一度生成する。
- 内容: precompute の段階で本番設定のまま 1 回だけ生成し、結果を覚えておく。
  `generate_macros` は覚えた結果を使う。判定条件
  (`is_complete() && !has_unresolved_names()`) は現行のまま。
  Step 1 の「bindings のみ」の層は不要になるので消す（公開シグネチャは
  変わらない）。
- 効果: Step 2 後から命令数 −9%、デバッグ実行 6.3 → 5.5 秒。
- 裏付け（5.42-threaded、試行 2,030 件）: 試行設定と本番設定で成否が
  食い違うマクロは 0 件。覚えた結果と本番の再生成結果は全件一致。
  本番生成のうち precompute を経ていないものは 0 件。
- リスク: 中。裏付けは 5.42-threaded だけで、他の版は未確認。成否が
  食い違うマクロがあると、inline 関数のカスケード降格が変わり、生成物が
  変わる。その場合は現行がすでに予測と結果の食い違いを抱えているという
  ことなので、握りつぶさずに個別に判断する。
- 最初の作業: 試行設定と本番設定の両方で生成して成否を突き合わせる計測
  （試作の `proto-b.pl` 相当）を全 leg で走らせ、食い違いが 0 件である
  ことを確かめてから切り替える。
- 更新する文書: `doc/architecture-rust-codegen.md`、
  `doc/architecture-inline-function-processing.md`、
  `doc/architecture-overview.md` の precompute の説明。

### Step 4: 依存クレートの整理（Step 1〜3 と独立。先に進めてもよい）

- `ureq`: build-dependency から外す。`LIBPERL_APIDOC_URL` の扱いは §7 判断 3。
  macrogen の `build.rs` はすでに `tar` コマンドを呼んでいるので、`curl`
  コマンドの呼び出しに置き換えるのが最も単純。
- `clap`: `cli` feature（既定で有効）の optional 依存にし、バイナリに
  `required-features = ["cli"]` を付ける。libperl-sys 側は
  `libperl-macrogen = { version = "...", default-features = false }` にする。
  既定で有効にしておけば `cargo install libperl-macrogen` と `cargo run`、
  既存スクリプトはそのまま動く。libperl-sys 側の 1 行は、`cli` feature の
  無い現行版に対しては何も変えないので、先に入れておける。
- 効果: クリーンビルドで 114 → 56 クレート、CPU 時間 192 → 122 秒、
  build script 実行の開始が 13.6 秒早まる。`ureq` だけなら libperl-rs 側の
  変更なしで 8.3 秒早まる。
- リスク: 低。生成器には触れない。`LIBPERL_APIDOC_URL` の利用者には
  挙動変更になるので README の記述を直す。
- 更新する文書: `README.md`、`doc/reference-cli-usage.md`、
  `doc/operations-apidoc-release.md`。

### Step 5: Phase 1 (プリプロセッサ) の高速化（要否は Step 4 後に判断）

Step 3 までで実行時間の 4 割がプリプロセスになる。着手時に再計測し、上位から
手を付ける。TinyCC Reference Rule に従い、先に `tinycc/tccpp.c` の該当箇所を
読んで文書化する。候補（割合は Step 3 後の 287 億に対する値）:

| 候補 | 割合 | TinyCC の対応箇所 |
|---|---|---|
| 字句解析の 1 バイト操作 (`peek` / `advance` が毎回 `skip_line_continuations` を呼ぶ) | 13.5% | `PEEKC`（`\` のときだけ `handle_stray`）、`parse_comment` の fast skip loop |
| 展開禁止集合 (`NoExpandRegistry` がトークンごとに `HashSet` を clone) | 11.3% | `macro_subst` の `nested_list` と再置換禁止の印 |
| `InternedStr` / `TokenId` キーの SipHash（整数キー向けの軽いハッシャに替える） | 10.7% + α | — |
| 偽分岐のスキップ (`preprocess_skip`) | 7.3% | `preprocess_skip` |

注意点:
- 展開禁止集合は、§3.7 の不具合（集合が本体トークンの ID に溜まる）と
  絡む。表現の変更と不具合の修正は別のコミットにする。
  1. まず集合をインターン化する（同じ内容の集合は 1 つの ID、和集合は
     メモ化）。判定結果を変えずに `HashSet` の clone を消せる。
  2. 不具合の修正（展開のたびに新しい ID を振る）はその後で、全 leg の
     生成物を比べて判断する。今の表現のまま新しい ID を振ると、登録が
     展開トークンの数だけ増えて遅くなる（リリースで 1.8 → 2.3 秒、
     メモリ 103 → 141 MB。1 回ずつの計測）。
  TinyCC は集合をトークンごとに持たず、展開中のマクロの連鎖と再置換
  禁止の印で判定する。これに乗り換えると判定が変わり得るので、採るなら
  2. と同じ扱いにする。
- ハッシャを替えると全 `HashMap` の反復順が変わる。Step 0 で決定性を確認して
  から、単独のコミットで行う。
- opt-level 0 で動くコードなので、最内ループではイテレータやクロージャ、
  `Option` の比較を避け、バイトを直接 `match` する書き方が効く。
- 見込み: プリプロセスの 3〜4 割減で、デバッグ実行 5.5 → 4.5 秒程度（推定）。

### Step 6: 文字列 ⇄ syn 往復の削減（要否は Step 5 後に判断）

メモ化しても、初出の入力には往復が残る（Step 3 後で 15.6%）。
- `syn::Expr` を持っている呼び出し元では、文字列化と `syn::parse_str` を
  飛ばして直接正規化する。
- `pretty_expr` は `quote!` → `syn::parse2::<File>` をやめ、`syn::File` を
  直接組み立てて prettyplease に渡す。

どちらも「印字して再パースした AST」と「手で組んだ AST」が同じである
ことが前提で、自明ではない（負数リテラル、文位置でのブロック式の扱いなど）。
旧経路と新経路の結果を全呼び出しで突き合わせる検証モードを先に作り、
全 leg で差が無いことを確認してから切り替える。

## 5. 検証ゲート

各コミットで:

1. `cargo test`（golden 回帰 `tests/rust_codegen_regression.rs` を含む）
2. ホスト perl での生成物が Step 0 の基準とバイト一致し、10 回実行して
   md5 が 1 種類であること
3. `perl scripts/multi-perl-smoke.pl --require 5.42-threaded`
   （`deterministic` が再生成してバイト比較する。回数は `--rerun N`）

各ステップの完了時に:

4. `scripts/multi-perl.tcl --all` を実行し、全 leg の `macro_bindings.rs`
   が Step 0 の基準とバイト一致すること（XFAIL / XPASS の変化が無いこと）
5. `scripts/multi-perl.tcl --downstream` を代表 leg（5.30 / 5.36 / 5.42 の
   両モード）で実行
6. **統合テスト `~/blob/libperl-rs/libperl-rs-build.zsh`**
7. callgrind で命令数を記録し、本書の表に追記する

生成物が変わるステップ（Step 0 の一部と、Step 3 で食い違いが見つかった場合）は、
差分の全行を確認してからコミットする。

## 6. 採らない案

- **libperl-rs 側で `[profile.dev.package.libperl-macrogen] opt-level` を
  上げる**: profile はワークスペースの root でしか効かないので、crates.io
  経由の利用者には届かない。クリーンビルドでは損にもなる（現状のコードで
  計測。依存は opt-level 0 のまま、コンパイルは lib + bin）:

  | opt-level | macrogen のコンパイル | 実行 | 合計 |
  |---|---|---|---|
  | 0 | 9.4 秒 | 17.0 秒 | 26.4 秒 |
  | 1 | 28.0 秒 | 9.6 秒 | 37.6 秒 |
  | 3 | 48.9 秒 | 7.4〜8.9 秒 | 約 57 秒 |

- **コード生成の並列化**: Step 3 後の生成は 2 秒弱で、残りは逐次処理の
  プリプロセスが中心。複雑さに見合わない。
- **serde の derive をやめる**: syn 3 と `serde_derive` が macrogen の
  コンパイル開始を約 2 秒遅らせているが、手書きのデシリアライザを保守する
  コストに見合わない。
- **ハッシャの固定で決定性を得る**: 反復順は安定するが、どの struct が
  先に来るかはハッシュ関数任せのままで、無関係な変更で出力が変わり得る。
  順序に依存する箇所を明示的に直す（Step 0）。
- **apidoc の展開を必要な版だけにする**: キャッシュが空のときの展開は
  0.2〜1.1 秒（計測のぶれが大きい。CI では毎回かかる）。効果が小さいので
  後回し。

## 7. 承認が必要な判断

1. **Step 0 の決定性の規則**: (a) struct 名順の先勝ち（推奨。出力は現行の
   多数派と一致）か、(b) 型が衝突する名前は登録しない（コメント 3 行が
   変わる。意味的には妥当）か。具体例は §4 Step 0 の「2 つの直し方」。
   **→ 決定 (2026-12-29): (a)**。`lazysv.end` のような無名 struct の
   メンバー型を正しく引く件は、後で取り組む（§9）。
2. **Step 1 のシグネチャと配置**: §4 Step 1 の案でよいか。逆引き表を
   (A) Phase 2 (`InferResult`) に置く（推奨）か、(B) `CodegenDriver::generate()`
   に置くか。
3. **`LIBPERL_APIDOC_URL` の扱い**: (a) `curl` コマンドの呼び出しに
   置き換える（推奨）、(b) `apidoc-download` feature の optional 依存にする、
   (c) 機能ごと廃止する。
4. **`clap` の feature 化**: `default = ["cli"]` とし、libperl-sys 側を
   `default-features = false` にする方針でよいか。
5. **Step 5 / Step 6 の要否**: Step 4 完了時の計測を見て決める。

## 8. 効果の見込み

| 段階 | 統合テスト全体 | うち macrogen 実行 |
|---|---|---|
| 現状 | 64.6 秒 | 16〜23 秒 |
| Step 0〜4 後（試作で実測） | 38.5 秒 | 5.4 秒 |
| Step 5〜6 後（推定） | 37 秒前後 | 4 秒前後 |

Step 4 後に残る約 38 秒の内訳は、依存のコンパイル 13 秒（syn 3 →
`serde_derive` → `serde` が macrogen の開始を律速）、macrogen 本体の
コンパイル 6.7 秒、build script のコンパイル 2.5 秒、bindgen の実行
4.7 秒、macrogen の実行 5.4 秒、sigdb + thx 1.3 秒、その他 0.9 秒、
libperl-sys のコンパイル 4.0 秒。

下流 (libperl-rs) 側の関連項目（本計画の範囲外）:
- `sigdb.rs` / `thx_bindings.rs` の生成で bindings.rs と
  `macro_bindings.rs` を syn で再パースしている（1.0〜2.4 秒）。macrogen
  が持っている関数一覧を渡す API を足せば省ける。

## 9. 後続課題（高速化とは別件）

計測の途中で見つかったもの。高速化のコミットには混ぜない。

1. **無名 struct / union のメンバー型を正しく引く**。
   `cx->blk_loop.state_u.lazysv.end` は struct を特定できず、名前だけの
   逆引き表から無関係な struct の整数型を引いている（`= NULL` が `= 0` に
   なる）。正しい型は bindings.rs の `block_loop__bindgen_ty_2__bindgen_ty_4`
   にある。後で取り組む（2026-12-29 合意）。
2. 名前だけの逆引き表で、型が割れる名前を登録しない（§4 Step 0 の (b)）。
   1. が進めば表に頼る場面が減るので、その後で要否を見直す。
3. `precompute_macro_generability` が `codegen_errors` を見ていない（§3.7）。
4. 相互再帰するマクロの展開結果が gcc と違う（§3.7）。
5. `--apidoc-to-json` の出力は key の順序が実行ごとに変わる
   （`ApidocDict.entries` は `HashMap` で、serde が反復順のまま書く）。
   `apidoc/*.json` を作り直すと全体が差分になる。読む側は順序に依らないので
   生成物には影響しない。key 順で書くようにすれば解消するが、既存ファイルの
   並びが 1 度だけ全部変わる。
6. デバッグ出力（`--debug-type-inference` や推論結果のダンプ）は、行の順序と
   `ExprId` の並びが `HashMap` の反復順のまま。
7. 実引数の事前展開は、使われない引数や `#` / `##` にしか使われない引数も
   展開している。TinyCC は最初の使用時にだけ展開する。Step 5 で
   プリプロセッサに手を入れるときに合わせて検討する。

## 付録 A: 計測手順

```console
# macrogen 単体（デバッグ = build.rs 内と同条件）
$ cargo build
$ time target/debug/libperl-macrogen samples/xs-wrapper.h --auto --gen-rust \
    --bindings samples/bindings.rs > tmp/out.rs

# 決定性（md5 が 1 種類になること）
$ for i in 1 2 3 4 5 6 7 8 9 10; do target/debug/libperl-macrogen samples/xs-wrapper.h \
    --auto --gen-rust --bindings samples/bindings.rs 2>/dev/null | md5sum; done | sort | uniq -c

# 命令数（デバッグで 5〜15 分かかる）
$ valgrind --tool=callgrind --callgrind-out-file=tmp/cg.out \
    target/debug/libperl-macrogen samples/xs-wrapper.h --auto --gen-rust \
    --bindings samples/bindings.rs > /dev/null
$ callgrind_annotate --inclusive=yes --threshold=100 tmp/cg.out > tmp/cg.incl.txt
```

callgrind の inclusive 表示は、再帰関数の内側の呼び出し（関数名の末尾に
`'2` が付く行）の値が実態より大きく出る。再帰関数は `'2` の付かない行で読む。

統合テストの内訳は `cargo build --timings` の HTML レポートから読む。
build script 内の内訳は、libperl-sys の build.rs の各段階の前後に
`Instant::now()` を入れ、`eprintln!` した値を
`target/debug/build/libperl-sys/*/stderr` から読んだ。

## 付録 B: 試作の所在

`tmp/perf-plan/`（gitignore 対象の一時領域。消えていてよい）:

- `prototype-A-C0-B-E.diff`: Step 0〜4 相当の試作の差分（変更 195 行）。
  適用済みの複製が `mg-c0b/`
- `proto-a.pl` / `proto-c0.pl` / `proto-b2.pl`: 複製に試作を当てるスクリプト
- `proto-b.pl` / `proto-cstat.pl`: Step 3 / Step 2 の前提を数える計測用の差し込み
- `cg-*.out`: callgrind の生データ（現状 / 各試作）
- `integ/build-*.log` / `integ/timings-*.html`: 統合テスト相当ビルドの
  ログと `cargo build --timings` のレポート
- `integ/build-rs-timing.diff`: libperl-sys の build.rs に入れたタイマー
- `hideset/cycle.c` / `hideset/order.c` / `proto-hs.pl`: §3.7 の相互再帰
  マクロの再現例と、新しい ID を振る試作

試作は効果と安全性の確認用で、所有権まわりは `Rc` で簡略化している。
実装は §4 のシグネチャ案に沿って書き直す。
