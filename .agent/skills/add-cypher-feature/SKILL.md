---
name: add-cypher-feature
description: Standart adımlarla yeni Cypher ifadesi, yan tümcesi veya operatörü ekleme prosedürü.
---

# Skill: Yeni Cypher Özelliği Ekleme (`add-cypher-feature`)

Bu skill, `rust-graph-db` içinde yeni bir Cypher anahtar sözcüğü, ifade (expression), operatör, yan tümce (clause) veya fonksiyon eklerken izlenmesi zorunlu uçtan uca mühendislik akışını tanımlar.

## Ne Zaman Kullanılır?
- Yeni bir Cypher yan tümcesi, alt sorgu veya DDL/introspection komutu eklerken.
- Yeni bir ifade/operatör, liste yüklemi, agregasyon veya yerleşik fonksiyon eklerken.
- Sorgu planlayıcı/yürütücü optimizasyonları (filtre füzyonu, `LIMIT` pushdown, streaming agregasyon) geliştirirken.

## Gerçek Dosya Haritası ve Semboller
1. **Çekirdek Tipler & Store Kancaları (`graph-core`):**
   - `crates/graph-core/src/value.rs` (`PropertyValue`, `eq_cypher`, `partial_cmp_cypher`, `cmp_order_by`)
   - `crates/graph-core/src/store.rs` (`GraphStore`: `for_each_*`, `has_property_index`, `create_property_index`, `drop_property_index`, `list_labels`, `list_rel_types`, `list_property_indexes`, `CompactionStats`, `compact_wal`)
   - `crates/graph-core/src/error.rs` (`GraphError::Parse`, `Planning`, `Execution`, `TypeError`)
2. **Lexer (`graph-cypher`):**
   - `crates/graph-cypher/src/lexer.rs` (`Span`, `Token`, `TokenKind` — **62 case-insensitive anahtar sözcük** + `=~`, `+=`, `Caret` (`^`), `Param(String)` (`$name`), `Lexer`, `tokenize`)
3. **AST (`graph-cypher`):**
   - `crates/graph-cypher/src/ast.rs` (`Query { explain, profile, clauses, union }`, `UnionBranch`, `ShortestPathMode::{Single, All}`, `ShowKind::{Indexes, Labels, RelationshipTypes}`, `MapProjectionItem::{Property, Entry, AllProperties}`, `Clause` [`Create`, `Match { optional, .. }`, `With`, `Unwind`, `Merge`, `Foreach`, `CallSubquery`, `Show`, `Set`, `Remove`, `Delete`, `Return`, `CreateIndex`, `DropIndex`], `WithClause`, `ReturnClause`, `Pattern { path_var, shortest_path: Option<ShortestPathMode>, start, segments }`, `SetItem`, `RemoveItem`, `ListPredicateKind`, `Expr` [incl. `Parameter`, `Reduce`, `MapProjection`], `UnaryOp`, `BinaryOp` [incl. `Pow`, `RegexMatch`])
4. **Parser (`graph-cypher`):**
   - `crates/graph-cypher/src/parser.rs` (`parse_query`, `MAX_EXPR_DEPTH = 64`, `has_list_comprehension_separator`, `parse_power_rhs`)
   - `crates/graph-cypher/src/lib.rs` (root re-exports)
5. **Frontend & Planner (`graph-engine`):**
   - `crates/graph-engine/src/frontend.rs` (`QueryEngine` [`execute`, `execute_with_params`, `explain`, `explain_with_params`, `profile`, `profile_with_params`], `query_to_logical`)
   - `crates/graph-engine/src/plan.rs` (`PlanExpr` [incl. `Parameter`, `Reduce(Box<PlanReduceExpr>)`, `MapProjection`, `try_eval_const_with_params`], `PlanReduceExpr`, `PlanMapProjectionItem`, `LogicalPlan`, `PhysicalPlan` [incl. `Unwind { early_limit }`, `ShortestPath { mode }`, `ForeachOp`, `CallSubquery`, `ShowOp`], `PhysicalPlan::explain`, `Planner::plan_with_params`, `optimize_physical_plan`)
6. **Executor, İfade Değerleyici & Sonuçlar (`graph-engine`):**
   - `crates/graph-engine/src/executor.rs` (`ExecutionConfig`, `DEFAULT_MAX_UNBOUNDED_HOPS`, `MAX_ALL_SHORTEST_PATHS`, `Executor`, `Executor::visit_plan`, streaming push `Aggregate` [`GroupKeyStore`, `FastHasher`, `CountDistinctSet`])
   - `crates/graph-engine/src/eval.rs` (`ExecCtx` [params + lock-free `regex_cache`], `eval_predicate`, `try_borrow_scalar`, **51 yerleşik fonksiyon**, `=~` regex)
   - `crates/graph-engine/src/result.rs` (`QueryParams`, `EvalValue::{Scalar, Node, Edge, Path, List, Map}`, `EvalValue::from_list`, `ExecutionStats`, `QueryResult { columns, rows, stats, profile }`, `QueryResult::format_table`, `QueryResult::profile_plan`)
7. **Testler, CLI & Studio:**
   - `crates/graph-cypher/src/{lexer,parser}.rs`
   - `crates/graph-engine/src/stage1_tests.rs` & `crates/graph-engine/tests/{engine_integration,phase3_cypher_and_perf,phase5_cypher_and_perf}.rs`
   - `crates/graph-cli/tests/e2e_cli.rs` & `crates/graph-studio/tests/studio_api.rs`
8. **Benchmark:**
   - `crates/graph-bench/benches/graph_benchmarks.rs`, `crates/graph-bench/src/{scenarios,neo4j}.rs`, `benchmarks/BENCHMARK_LOG.md`

## Mevcut Kapsam Özeti
- **62 Anahtar Sözcük:** `CREATE`, `MATCH`, `OPTIONAL`, `WHERE`, `WITH`, `UNWIND`, `MERGE`, `ON`, `FOREACH`, `CALL`, `SHOW`, `INDEXES`, `LABELS`, `RELATIONSHIP`, `TYPES`, `SET`, `REMOVE`, `DELETE`, `DETACH`, `RETURN`, `UNION`, `ALL`, `EXPLAIN`, `PROFILE`, `INDEX`, `DROP`, `FOR`, `IF`, `SHORTESTPATH`, `ALLSHORTESTPATHS`, `REDUCE`, `CASE`, `WHEN`, `THEN`, `ELSE`, `END`, `EXISTS`, `ANY`, `NONE`, `SINGLE`, `DISTINCT`, `AS`, `ORDER`, `BY`, `ASC`/`ASCENDING`, `DESC`/`DESCENDING`, `SKIP`, `LIMIT`, `AND`, `OR`, `XOR`, `NOT`, `IS`, `NULL`, `TRUE`, `FALSE`, `IN`, `CONTAINS`, `STARTS`, `ENDS`.
- **11 Agregasyon Formu (10 adlandırılmış + `COUNT(*)`, `RETURN` & `WITH` + `GROUP BY` + `DISTINCT`):** `COUNT(*)`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `COLLECT`, `stDev`, `stDevP`, `percentileDisc`, `percentileCont`.
- **51 Yerleşik Fonksiyon (case-insensitive):** `id`, `elementId`, `labels`, `type`, `keys`, `properties`, `size`, `length`, `nodes`, `relationships`, `startNode`, `endNode`, `head`, `last`, `tail`, `range`, `reverse`, `coalesce`, `isEmpty`, `toInteger`, `toIntegerOrNull`, `toFloat`, `toFloatOrNull`, `toString`, `toBoolean`, `toBooleanOrNull`, `toLower`, `toUpper`, `trim`, `ltrim`, `rtrim`, `replace`, `split`, `substring`, `left`, `right`, `abs`, `ceil`, `floor`, `round`, `sqrt`, `sign`, `e`, `pi`, `log`, `log10`, `exp`, `sin`, `cos`, `tan`, `timestamp`.

## Zorunlu Uygulama Adımları
1. **Sözleşme ve Semantik Tasarım:** Cypher üç-değerli mantık (`true`/`false`/`null`), `Int`/`Float` eşitliği ve boş grup agregasyon kurallarını (`count=0`, `sum=0`, `stDev`/`stDevP` `<=1` için `0.0`, `avg/min/max/percentile*=null`, `collect=[]`) koru.
2. **Lexer & Tokenlar (`crates/graph-cypher/src/lexer.rs`):** Case-insensitive anahtar sözcük eşlemesi, 1-tabanlı `Span { line, column }`, `$param` için doğrudan `TokenKind::Param(String)` ve bağlamsal anahtar sözcükler için `RawToken` bayt dilimi korumasını sürdür.
3. **AST & Parser (`crates/graph-cypher/src/{ast,parser}.rs`):**
   - Öncelik sırası (düşük -> yüksek): `OR` < `XOR` < `AND` < `NOT` < karşılaştırmalar (`=`, `<>`/`!=`, `<`, `<=`, `>`, `>=`) < yüklemler (`IS [NOT] NULL`, `IN`, `CONTAINS`, `STARTS WITH`, `ENDS WITH`, `=~`) < `+`/`-` < `*`/`/`/`%` < tekli `-` < `^` (sol-birleşmeli, RHS'de tekli `-` izinli: `-2^2 == -(2^2)`, `2^-1 == 2^(-1)`, `2^3^2 == (2^3)^2`) < son-ek (`.key`, `[idx]`, `[a..b]`, `{ .prop, k: v, .* }`, `:Label`) / birincil.
   - Tüm özyinelemeli ifade ve alt sorgu yollarında `MAX_EXPR_DEPTH = 64` derinlik korumasını sürdür.
4. **Frontend & Planner (`crates/graph-engine/src/{frontend,plan}.rs`):**
   - AST düğümünü `LogicalPlan`/`PlanExpr`'e çevir; `referenced_vars()` kapsamını doğrula.
   - `PlanExpr` boyutunu küçük tutmak için nadir/ağır yükleri kutula (`Box<PlanReduceExpr>` gibi).
   - Bilinen `$param` değerlerini `try_eval_const_with_params` ile `PropertyIndexSeek` ve `SKIP`/`LIMIT` `early_limit` pushdown'a katla.
   - Yeni `PhysicalPlan` varyantları için `PhysicalPlan::explain()` ve `PROFILE` metriklerini güncelle.
5. **Executor & Eval (`crates/graph-engine/src/{executor,eval}.rs`):**
   - Yalnızca `graph_core::GraphStore` trait'i üzerinden konuş; `graph-storage` iç detaylarına erişme.
   - Sıcak döngülerde `visit_plan(&mut ExecRow, &mut ExecCtx<'_>)`, `eval_predicate` ve `try_borrow_scalar` sıfır-klonlu yollarını koru.
6. **Doğrulama, Benchmark & Kendini Güncelleme:**
   - `cargo test --workspace` ve `cargo clippy --workspace --all-targets -- -D warnings`.
   - Performans etkileyen değişiklikte `cargo run --release -p graph-bench -- --compare-neo4j` ile `%5` regresyon kapısını doğrula.
   - Yeni keşfedilen gramer/plan/executor kurallarını aşağıdaki bölüme işle.

## Öğrenilen Kurallar ve Tuzaklar
1. **Float vs. Aralık (`..`) Lookahead (`lexer.rs`):** `.` yalnızca ardından ASCII rakam geliyorsa ondalık nokta olarak tüketilir; `*1..3` ve `xs[1..3]` doğru biçimde `Int, DotDot, Int` olarak ayrışır.
2. **`labels(...)` Anahtar Sözcük Çakışması ve `$param` Lexing (`lexer.rs`, `parser.rs`):** `SHOW LABELS` için `LABELS` anahtar sözcük yapıldığında yerleşik `labels(n)` çağrısıyla çakışır; `parse_primary`, `TokenKind::Labels` + `(` dizisini normal `FunctionCall` olarak ayrıştırır. `$name` doğrudan `TokenKind::Param(String)` olarak lex'lenerek `$limit`, `$skip`, `$all`, `$show` gibi parametrelerin anahtar sözcük tablosuna takılması önlenir.
3. **Liste Comprehension & `EXISTS(...)` Ayrımı (`parser.rs`, `plan.rs`):** `[ident IN` sonrası geri izlemesiz `has_list_comprehension_separator` taraması `.`/`:` sonrasındaki bağlamsal anahtar sözcükleri yok sayar. `ExistsPattern` tüm dış kalıp değişkenlerini `referenced_vars()` içinde tutar ki iki dış değişkene bağlı bir `EXISTS` yüklemi değişkenlerden biri bağlanmadan aşağı itilmesin.
4. **Akışlı Ziyaretçide Tip-Özyineleme & Borrow Ayrımı (`executor.rs`):** Özyinelemeli `visit_plan<S, F>` closure sarmalamasıyla monomorphization limitine çarpar; ayrıca tüketici closure'ların `ExecCtx` (parametreler + regex önbelleği) ödünç alabilmesi için `emit: &mut dyn FnMut(&mut ExecRow, &mut ExecCtx<'_>) -> Result<ControlFlow<()>>` imzası kullanılır (sıfır `RefCell`, sıfır heap tahsisi).
5. **Filtre Füzyonu, `LIMIT` Pushdown & Streaming Agregasyon (`plan.rs`, `executor.rs`):**
   - `optimize_physical_plan`, `early_limit = skip + limit` sınırını yalnızca 1'e-1 operatörlerden (`Project`/`WithProject`/`ResetScope`/`BindPath`) filtre-tamamlamış scan/expand/`Unwind` düğümlerine iter; asla birleştirilmemiş `Filter`, `Sort`, `Distinct`, `Aggregate` veya mutasyonların altına itmez.
   - `GroupKeyStore::SingleKey` + `FastHasher` + 1-girişli `(NodeId, group_idx)` yerellik önbelleği + `CountDistinctSet::{Nodes, Edges}` `Node`/`Edge` klonlamadan streaming push agregasyon yapar (`WITH + Aggregation` ~4.8x hızlandı); lazy `UNWIND range(...)` + `early_limit` `UNWIND ... LIMIT 50` sorgusunu ~4.8x hızlandırdı.
6. **`PlanExpr` Boyutu & İlişkili `CALL { ... }` Planlaması (`plan.rs`):** Çoklu `String` içeren nadir `PlanExpr` varyantlarını `Box<...>` içine almak (`Box<PlanReduceExpr>`) sıkı `MERGE`/`SET` mikro-benchmark'larında yığın şişmesini (+%6 regresyonu) önler. İlişkili `CALL { WITH p ... }` alt sorgularında her `UNION` dalının en altındaki `LogicalPlan::SingleRow` yaprağı `LogicalPlan::Argument`'e çevrilir ve `arg_bound` dış değişkenlerle tohumlanır.
7. **Heterojen Liste & Workspace Lint Disiplini (`result.rs`):** Yalnızca skaler içeren listeler `EvalValue::from_list` ile `EvalValue::Scalar(PropertyValue::List)` içinde tutulur; `unwrap_used = "deny"`, `expect_used = "deny"`, `panic_in_result_fn = "warn"` ve `missing_debug_implementations = "warn"` kuralları + MSRV `1.78` korunur.
