---
name: add-cypher-feature
description: Standart adımlarla yeni Cypher ifadesi, yan tümcesi veya operatörü ekleme prosedürü.
---

# Skill: Yeni Cypher Özelliği Ekleme (`add-cypher-feature`)

Bu skill, `rust-graph-db` içinde yeni bir Cypher anahtar sözcüğü, ifade (expression), operatör, yan tümce (clause) veya fonksiyon eklerken izlenmesi zorunlu uçtan uca mühendislik akışını tanımlar.

## Ne Zaman Kullanılır?
- Yeni bir Cypher yan tümcesi veya DDL komutu eklerken.
- Yeni bir ifade/operatör, liste yüklemi, agregasyon veya yerleşik fonksiyon eklerken.
- Sorgu planlayıcı optimizasyonları (filtre füzyonu, `LIMIT` pushdown, akışlı yürütme) geliştirirken.

## Gerçek Dosya Haritası ve Semboller
1. **Çekirdek Tipler & Store Kancaları (`graph-core`):**
   - `crates/graph-core/src/value.rs` (`PropertyValue`, `eq_cypher`, `partial_cmp_cypher`, `cmp_order_by`)
   - `crates/graph-core/src/store.rs` (`GraphStore`: `for_each_*`, `has_property_index`, `create_property_index`, `drop_property_index`, `list_labels`, `list_rel_types`, `list_property_indexes`)
   - `crates/graph-core/src/error.rs` (`GraphError::Parse`, `Planning`, `Execution`, `TypeError`)
2. **Lexer (`graph-cypher`):**
   - `crates/graph-cypher/src/lexer.rs` (`Span`, `Token`, `TokenKind` — 52 case-insensitive anahtar sözcük + `=~`, `+=` operatörleri, `Lexer`, `tokenize`)
3. **AST (`graph-cypher`):**
   - `crates/graph-cypher/src/ast.rs` (`Query { explain, clauses, union }`, `UnionBranch`, `Clause` [`Create`, `Match { optional, .. }`, `With`, `Unwind`, `Merge`, `Set`, `Remove`, `Delete`, `Return`, `CreateIndex`, `DropIndex`], `WithClause`, `ReturnClause`, `Pattern { path_var, shortest_path, start, segments }`, `SetItem`, `RemoveItem`, `ListPredicateKind`, `Expr`, `UnaryOp`, `BinaryOp`)
4. **Parser (`graph-cypher`):**
   - `crates/graph-cypher/src/parser.rs` (`parse_query`, `MAX_EXPR_DEPTH = 64`, `has_list_comprehension_separator`)
   - `crates/graph-cypher/src/lib.rs` (root re-exports)
5. **Frontend & Planner (`graph-engine`):**
   - `crates/graph-engine/src/frontend.rs` (`QueryEngine`, `query_to_logical`)
   - `crates/graph-engine/src/plan.rs` (`PlanExpr`, `LogicalPlan`, `PhysicalPlan`, `PhysicalPlan::explain`, `Planner`, `optimize_physical_plan`)
6. **Executor, İfade Değerleyici & Sonuçlar (`graph-engine`):**
   - `crates/graph-engine/src/executor.rs` (`ExecutionConfig`, `DEFAULT_MAX_UNBOUNDED_HOPS`, `Executor`, `Executor::visit_plan`)
   - `crates/graph-engine/src/eval.rs` (ifade değerlendirme, `try_borrow_scalar`, 39 yerleşik fonksiyon, `=~` regex)
   - `crates/graph-engine/src/result.rs` (`EvalValue::{Scalar, Node, Edge, Path, List, Map}`, `EvalValue::from_list`, `ExecutionStats`, `QueryResult`, `QueryResult::format_table`)
7. **Testler, CLI & Studio:**
   - `crates/graph-cypher/src/{lexer,parser}.rs`
   - `crates/graph-engine/src/stage1_tests.rs` & `crates/graph-engine/tests/`
   - `crates/graph-cli/tests/e2e_cli.rs` & `crates/graph-studio/tests/studio_api.rs`
8. **Benchmark:**
   - `crates/graph-bench/benches/graph_benchmarks.rs`, `crates/graph-bench/src/{scenarios,neo4j}.rs`, `benchmarks/BENCHMARK_LOG.md`

## Mevcut Kapsam Özeti
- **52 Anahtar Sözcük:** `CREATE`, `MATCH`, `OPTIONAL`, `WHERE`, `WITH`, `UNWIND`, `MERGE`, `ON`, `SET`, `REMOVE`, `DELETE`, `DETACH`, `RETURN`, `UNION`, `ALL`, `EXPLAIN`, `INDEX`, `DROP`, `FOR`, `IF`, `SHORTESTPATH`, `CASE`, `WHEN`, `THEN`, `ELSE`, `END`, `EXISTS`, `ANY`, `NONE`, `SINGLE`, `DISTINCT`, `AS`, `ORDER`, `BY`, `ASC`/`ASCENDING`, `DESC`/`DESCENDING`, `SKIP`, `LIMIT`, `AND`, `OR`, `XOR`, `NOT`, `IS`, `NULL`, `TRUE`, `FALSE`, `IN`, `CONTAINS`, `STARTS`, `ENDS`.
- **7 Agregasyon (`RETURN` & `WITH` + `GROUP BY` + `DISTINCT`):** `COUNT(*)`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `COLLECT`.
- **39 Yerleşik Fonksiyon (case-insensitive):** `id`, `elementId`, `labels`, `type`, `keys`, `properties`, `size`, `length`, `nodes`, `relationships`, `startNode`, `endNode`, `head`, `last`, `tail`, `range`, `reverse`, `coalesce`, `toInteger`, `toFloat`, `toString`, `toBoolean`, `toLower`, `toUpper`, `trim`, `ltrim`, `rtrim`, `replace`, `split`, `substring`, `left`, `right`, `abs`, `ceil`, `floor`, `round`, `sqrt`, `sign`, `timestamp`.

## Zorunlu Uygulama Adımları
1. **Sözleşme ve Semantik Tasarım:** Cypher üç-değerli mantık (`true`/`false`/`null`), `Int`/`Float` eşitliği ve boş grup agregasyon kurallarını (`count=0`, `sum=0`, `avg/min/max=null`, `collect=[]`) koru.
2. **Lexer & Tokenlar (`crates/graph-cypher/src/lexer.rs`):** Case-insensitive anahtar sözcük eşlemesi, 1-tabanlı `Span { line, column }` ve bağlamsal anahtar sözcükler için `RawToken` bayt dilimi korumasını sürdür.
3. **AST & Parser (`crates/graph-cypher/src/{ast,parser}.rs`):**
   - Öncelik sırası (düşük -> yüksek): `OR` < `XOR` < `AND` < `NOT` < karşılaştırmalar (`=`, `<>`/`!=`, `<`, `<=`, `>`, `>=`) < yüklemler (`IS [NOT] NULL`, `IN`, `CONTAINS`, `STARTS WITH`, `ENDS WITH`, `=~`) < `+`/`-` < `*`/`/`/`%` < tekli `-` < son-ek (`.key`, `[idx]`, `[a..b]`, `:Label`) / birincil.
   - Yeni özyinelemeli ifade yollarında `MAX_EXPR_DEPTH = 64` derinlik korumasını sürdür.
4. **Frontend & Planner (`crates/graph-engine/src/{frontend,plan}.rs`):**
   - AST düğümünü `LogicalPlan`/`PlanExpr`'e çevir; `referenced_vars()` kapsamını doğrula.
   - Anchor seçim hiyerarşisini (`PropertyIndexSeek` > en düşük `label_count`'lu `LabelScan` > `AllNodesScan`), post-expand filtre füzyonunu ve `early_limit` pushdown kurallarını koru.
   - Yeni `PhysicalPlan` varyantları için `PhysicalPlan::explain()` çıktısını güncelle.
5. **Executor & Eval (`crates/graph-engine/src/{executor,eval}.rs`):**
   - Yalnızca `graph_core::GraphStore` trait'i üzerinden konuş; `graph-storage` iç detaylarına erişme.
   - Sıcak döngülerde `visit_plan` akış ziyaretçisi ve `try_borrow_scalar` sıfır-klonlu karşılaştırma yolunu koru.
6. **Doğrulama, Benchmark & Kendini Güncelleme:**
   - `cargo test --workspace` ve `cargo clippy --workspace --all-targets -- -D warnings`.
   - Performans etkileyen değişiklikte `cargo run --release -p graph-bench -- --compare-neo4j` ile `%5` regresyon kapısını doğrula.
   - Yeni keşfedilen gramer/plan/executor kurallarını aşağıdaki bölüme işle.

## Öğrenilen Kurallar ve Tuzaklar
1. **Float vs. Aralık (`..`) Lookahead (`lexer.rs`):** `.` yalnızca ardından ASCII rakam geliyorsa ondalık nokta olarak tüketilir; böylece `*1..3` ve liste dilimi `xs[1..3]` doğru biçimde `Int, DotDot, Int` olarak ayrışır.
2. **Liste Comprehension vs. Liste Literali Ayrımı (`parser.rs`):** `[ident IN` ardından geri izlemesiz `has_list_comprehension_separator` taraması `.`/`:` sonrasındaki bağlamsal anahtar sözcükleri yok sayarak üst düzey `WHERE` veya `|` arar; `[a IN b.where]` liste literali olarak kalırken `[x IN a.case WHERE x > 1 | x]` `ListComprehension` olur.
3. **`EXISTS(...)` Kalıp vs. İfade Ayrımı (`parser.rs`):** Argüman graf kalıbıysa (`(a)-[:R]->(b)`, `(:Label)`, `p = (...)`, `shortestPath(...)`, `(a:Label)`) `ExistsPattern`, değilse (`EXISTS(n.prop)`, `EXISTS((a) - b)`) `ExistsExpr` ayrıştırılır. `ExistsPattern` içindeki tüm dış kalıp değişkenleri `referenced_vars()` içinde korunmalıdır ki iki dış değişkene bağlı bir `EXISTS` yüklemi değişkenlerden biri bağlanmadan aşağı itilmesin.
4. **Akışlı Ziyaretçide Tip-Özyineleme Tuzağı (`executor.rs`):** Özyinelemeli push tabanlı `visit_plan<S, F>` her operatörde yeni bir closure sarmalarsa Rust derleyicisi `reached the recursion limit while instantiating` hatası verir; çözümü `emit: &mut dyn FnMut(&mut ExecRow) -> Result<ControlFlow<()>>` kullanmaktır (sıfır heap tahsisi + kırılmış monomorphization özyinelemesi).
5. **Filtre Füzyonu ve `LIMIT` Pushdown Güvenliği (`plan.rs`, `executor.rs`):** `optimize_physical_plan`, statik `early_limit = skip + limit` sınırını yalnızca 1'e-1 operatörlerden (`Project`/`WithProject`/`ResetScope`/`BindPath`) filtre-tamamlamış scan/expand düğümlerine iter; asla birleştirilmemiş `Filter`, `Sort`, `Distinct`, `Aggregate` veya mutasyonların altına itmez. Bu optimizasyon + tek stack-reused `ExecRow` + `try_borrow_scalar` sayesinde 10k grafında filtreli `MATCH ... WHERE ... LIMIT 100` sorgusu canlı Neo4j kıyaslamasında **40.9x** (Criterion `42.7x`), 3-hop traversal **4.2x** (Criterion `11.6x`) hızlandı.
6. **Heterojen Liste vs. Özellik Depolama (`result.rs`):** Yalnızca skaler içeren listeler `EvalValue::from_list` ile `EvalValue::Scalar(PropertyValue::List)` içinde tutulur; `nodes(p)`, `relationships(p)`, `collect(n)` gibi varlık listeleri `EvalValue::List` kullanır ve ikisi ortak `DistinctKey::List` / sıralama düzeyi paylaşır.
7. **Workspace Lint Disiplini:** `unwrap_used = "deny"`, `expect_used = "deny"`, `panic_in_result_fn = "warn"` (`-D warnings` altında hata) ve `missing_debug_implementations = "warn"` etkindir; MSRV `1.78` uyumluluğu korunur.
