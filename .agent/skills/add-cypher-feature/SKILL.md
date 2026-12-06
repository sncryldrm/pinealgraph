---
name: add-cypher-feature
description: Standart adımlarla yeni Cypher ifadesi, yan tümcesi veya operatörü ekleme prosedürü.
---

# Skill: Yeni Cypher Özelliği Ekleme (`add-cypher-feature`)

Bu skill, `rust-graph-db` içinde yeni bir Cypher anahtar sözcüğü, ifade (expression), operatör, yan tümce (clause), prosedür veya fonksiyon eklerken izlenmesi zorunlu uçtan uca mühendislik akışını tanımlar.

## Ne Zaman Kullanılır?
- Yeni bir Cypher yan tümcesi, `CALL` prosedürü, alt sorgu ifadesi veya DDL/introspection komutu eklerken.
- Yeni bir ifade/operatör, liste yüklemi, agregasyon veya yerleşik fonksiyon eklerken.
- Sorgu planlayıcı/yürütücü optimizasyonları (`PropertyRangeSeek`, filtre füzyonu, `LIMIT` pushdown, `PreparedQuery`, streaming agregasyon) geliştirirken.

## Gerçek Dosya Haritası ve Semboller
1. **Çekirdek Tipler & Store Kancaları (`graph-core`):**
   - `crates/graph-core/src/value.rs` (`PropertyValue`, `eq_cypher`, `partial_cmp_cypher`, `cmp_order_by`)
   - `crates/graph-core/src/store.rs` (`GraphStore`: `schema_version`, `for_each_*`, `is_wal_enabled`, `in_transaction`/`begin_transaction`/`commit_transaction`/`rollback_transaction`, `has_property_index`/`create_property_index`/`drop_property_index`/`list_property_indexes`, `has_range_index`/`create_range_index`/`drop_range_index`/`list_range_indexes`/`for_each_node_by_property_range`, `has_unique_constraint`/`create_unique_constraint`/`drop_unique_constraint`/`list_unique_constraints`, `list_labels`, `list_rel_types`, `CompactionStats`, `compact_wal`)
   - `crates/graph-core/src/error.rs` (`GraphError::Parse`, `Planning`, `Execution`, `TypeError`, `ConstraintViolation`, `TransactionError`)
2. **Lexer (`graph-cypher`):**
   - `crates/graph-cypher/src/lexer.rs` (`Span`, `Token`, `TokenKind` — **72 case-insensitive anahtar sözcük** + `=~`, `+=`, `Caret` (`^`), `Param(String)` (`$name`), `Lexer`, `tokenize`)
3. **AST (`graph-cypher`):**
   - `crates/graph-cypher/src/ast.rs` (`Query { explain, profile, clauses, union }`, `UnionBranch`, `IndexKind::{Exact, Range}`, `YieldItem`, `ShortestPathMode::{Single, All}`, `ShowKind::{Indexes, Labels, RelationshipTypes, Constraints}`, `MapProjectionItem`, `Clause` [`Create`, `Match { optional, .. }`, `With`, `Unwind`, `Merge`, `Foreach`, `CallSubquery`, `CallProcedure`, `Show`, `Set`, `Remove`, `Delete`, `Return`, `CreateIndex`, `DropIndex`, `CreateConstraint`, `DropConstraint`, `BeginTransaction`, `CommitTransaction`, `RollbackTransaction`], `Expr` [incl. `Parameter`, `Reduce`, `MapProjection`, `ExistsSubquery`, `CountSubquery`, `CollectSubquery`], `UnaryOp`, `BinaryOp` [incl. `Pow`, `RegexMatch`])
4. **Parser (`graph-cypher`):**
   - `crates/graph-cypher/src/parser.rs` (`parse_query`, `MAX_EXPR_DEPTH = 64`, `has_list_comprehension_separator`, `parse_power_rhs`, `parse_keyword_function_call`, `parse_ident_primary`)
   - `crates/graph-cypher/src/lib.rs` (root re-exports)
5. **Frontend & Planner (`graph-engine`):**
   - `crates/graph-engine/src/frontend.rs` (`QueryEngine` [`execute`, `execute_with_params`, `explain`, `explain_with_params`, `profile`, `profile_with_params`, `prepare`, `plan_template`, `execute_prepared`, `execute_prepared_plan`, `explain_prepared`, `profile_prepared`, `profile_prepared_plan`], `PreparedQuery`, `query_to_logical`)
   - `crates/graph-engine/src/plan.rs` (`RangeBound`, `PlanExpr` [incl. `contains_parameter`, `Parameter`, `Reduce(Box<PlanReduceExpr>)`, `MapProjection`, `ExistsSubquery`, `CountSubquery`, `CollectSubquery`, `try_eval_const_with_params`], `LogicalPlan`, `PhysicalPlan` [incl. `PropertyIndexSeek { value_param }`, `PropertyIndexJoin`, `PropertyRangeSeek`, `Unwind { early_limit }`, `ShortestPath { mode }`, `ForeachOp`, `CallSubquery`, `CallProcedure`, `CreateConstraintOp`, `DropConstraintOp`, `ShowOp`, `BeginTransactionOp`, `CommitTransactionOp`, `RollbackTransactionOp`], `PhysicalPlan::explain`, `Planner::{plan_with_params, plan_template}`, `PlanBuildContext::{template_mode, template_blocked}`, `optimize_physical_plan`, `extract_var_prop_eq_or_param`, `extract_var_prop_dynamic_eq`, `find_dynamic_index_join_anchor`)
6. **Algoritmalar, Executor, İfade Değerleyici & Sonuçlar (`graph-engine`):**
   - `crates/graph-engine/src/algo.rs` (6 dahili graf/vektör algoritması + 5 `db.*` prosedürü; `exec_knn` dahil)
   - `crates/graph-engine/src/executor.rs` (`ExecutionConfig`, `DEFAULT_MAX_UNBOUNDED_HOPS`, `MAX_ALL_SHORTEST_PATHS`, `Executor`, `Executor::visit_plan`, akışlı üst-düzey `CreateOp` & `exec_create` batch node/edge fast path'leri, `resolve_seek_value`, `plan_needs_implicit_tx`, `exec_property_index_join`, streaming push `Aggregate` [`GroupKeyStore`, `FastHasher`, `CountDistinctSet`])
   - `crates/graph-engine/src/eval.rs` (`ExecCtx` [params, sıfır-klon `param_lists`, lock-free `regex_cache`], `BindingValue::ParamElem`, `materialize_binding`, `IndexKeyRef`/`try_borrow_index_key`, `eval_predicate`, `try_borrow_scalar`, **57 yerleşik fonksiyon**, `=~` regex)
   - `crates/graph-engine/src/result.rs` (`QueryParams`, `EvalValue::{Scalar, Node, Edge, Path, List, Map}`, `EvalValue::from_list`, `ExecutionStats`, `QueryResult { columns, rows, stats, profile }`, `QueryResult::format_table`, `QueryResult::format_table_with_stats`, `QueryResult::profile_plan`)
7. **Testler, CLI & Studio:**
   - `crates/graph-cypher/src/{lexer,parser}.rs`
   - `crates/graph-engine/src/stage1_tests.rs` & `crates/graph-engine/tests/{engine_integration,phase3_cypher_and_perf,phase5_cypher_and_perf,phase6_algo_range_constraints,phase7_tx_and_vector}.rs`
   - `crates/graph-cli/tests/e2e_cli.rs` & `crates/graph-studio/tests/studio_api.rs`
8. **Benchmark:**
   - `crates/graph-bench/benches/graph_benchmarks.rs`, `crates/graph-bench/src/{scenarios,neo4j}.rs`, `benchmarks/BENCHMARK_LOG.md`

## Mevcut Kapsam Özeti
- **72 Anahtar Sözcük:** `CREATE`, `MATCH`, `OPTIONAL`, `WHERE`, `WITH`, `UNWIND`, `MERGE`, `ON`, `FOREACH`, `CALL`, `YIELD`, `SHOW`, `INDEXES`, `LABELS`, `RELATIONSHIP`, `TYPES`, `RANGE`, `CONSTRAINT`, `CONSTRAINTS`, `REQUIRE`, `UNIQUE`, `BEGIN`, `COMMIT`, `ROLLBACK`, `TRANSACTION`, `SET`, `REMOVE`, `DELETE`, `DETACH`, `RETURN`, `UNION`, `ALL`, `EXPLAIN`, `PROFILE`, `INDEX`, `DROP`, `FOR`, `IF`, `SHORTESTPATH`, `ALLSHORTESTPATHS`, `REDUCE`, `CASE`, `WHEN`, `THEN`, `ELSE`, `END`, `EXISTS`, `ANY`, `NONE`, `SINGLE`, `DISTINCT`, `AS`, `ORDER`, `BY`, `ASC`/`ASCENDING`, `DESC`/`DESCENDING`, `SKIP`, `LIMIT`, `AND`, `OR`, `XOR`, `NOT`, `IS`, `NULL`, `TRUE`, `FALSE`, `IN`, `CONTAINS`, `STARTS`, `ENDS`.
- **11 Agregasyon Formu (10 adlandırılmış + `COUNT(*)`, `RETURN` & `WITH` + `GROUP BY` + `DISTINCT`):** `COUNT(*)`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `COLLECT`, `stDev`, `stDevP`, `percentileDisc`, `percentileCont`.
- **57 Yerleşik Fonksiyon (case-insensitive):** `id`, `elementId`, `labels`, `type`, `keys`, `properties`, `size`, `length`, `nodes`, `relationships`, `startNode`, `endNode`, `head`, `last`, `tail`, `range`, `reverse`, `coalesce`, `isEmpty`, `toInteger`, `toIntegerOrNull`, `toFloat`, `toFloatOrNull`, `toString`, `toStringOrNull`, `toBoolean`, `toBooleanOrNull`, `toLower`, `toUpper`, `trim`, `ltrim`, `rtrim`, `replace`, `split`, `substring`, `left`, `right`, `abs`, `ceil`, `floor`, `round`, `sqrt`, `sign`, `e`, `pi`, `log`, `log10`, `exp`, `sin`, `cos`, `tan`, `timestamp`, `randomUUID`, `date`, `cosineSimilarity`, `euclideanDistance`, `dotProduct`.
- **11 Yerleşik `CALL` Prosedürü (`src/algo.rs`, case-insensitive):** `algo.pageRank`, `algo.connectedComponents`, `algo.dijkstra`, `algo.triangleCount`, `algo.degree`, `algo.knn`, `db.stats`, `db.labels`, `db.relationshipTypes`, `db.indexes`, `db.constraints`.

## Zorunlu Uygulama Adımları
1. **Sözleşme ve Semantik Tasarım:** Cypher üç-değerli mantık (`true`/`false`/`null`), `Int`/`Float` eşitliği ve boş grup agregasyon kurallarını (`count=0`, `sum=0`, `stDev`/`stDevP` `<=1` için `0.0`, `avg/min/max/percentile*=null`, `collect=[]`) koru.
2. **Lexer & Tokenlar (`crates/graph-cypher/src/lexer.rs`):** Case-insensitive anahtar sözcük eşlemesi, 1-tabanlı `Span { line, column }`, `$param` için doğrudan `TokenKind::Param(String)` ve bağlamsal anahtar sözcükler için `RawToken` bayt dilimi korumasını sürdür.
3. **AST & Parser (`crates/graph-cypher/src/{ast,parser}.rs`):**
   - Öncelik sırası (düşük -> yüksek): `OR` < `XOR` < `AND` < `NOT` < karşılaştırmalar (`=`, `<>`/`!=`, `<`, `<=`, `>`, `>=`) < yüklemler (`IS [NOT] NULL`, `IN`, `CONTAINS`, `STARTS WITH`, `ENDS WITH`, `=~`) < `+`/`-` < `*`/`/`/`%` < tekli `-` < `^` (sol-birleşmeli, RHS'de tekli `-` izinli) < son-ek (`.key`, `[idx]`, `[a..b]`, `{ .prop, k: v, .* }`, `:Label`) / birincil.
   - Tüm özyinelemeli ifade, prosedür argümanı ve alt sorgu yollarında `MAX_EXPR_DEPTH = 64` derinlik korumasını sürdür; `parse_primary` / `parse_clause` dallarını debug yığın taşmasını önlemek için out-of-line yardımcılarda tut.
4. **Frontend & Planner (`crates/graph-engine/src/{frontend,plan}.rs`):**
   - Anchor seçim hiyerarşisini koru: `PropertyIndexSeek` > `PropertyRangeSeek` > en düşük `label_count`'lu `LabelScan` > `AllNodesScan`.
   - `PlanExpr` boyutunu küçük tutmak için ağır/nadir varyantları kutula (`Box<PlanReduceExpr>`, `Box<LogicalPlan>`).
   - Bilinen `$param` değerlerini `try_eval_const_with_params` ile `PropertyIndexSeek`, `PropertyRangeSeek` ve `SKIP`/`LIMIT` `early_limit` pushdown'a katla.
   - Yeni `PhysicalPlan` varyantları için `PhysicalPlan::explain()` ve `PROFILE` metriklerini güncelle.
5. **Executor, Eval & Algo (`crates/graph-engine/src/{executor,eval,algo}.rs`):**
   - Yalnızca `graph_core::GraphStore` trait'i üzerinden konuş; `graph-storage` iç detaylarına erişme.
   - Sıcak döngülerde `visit_plan(&mut ExecRow, &mut ExecCtx<'_>)`, `eval_predicate` ve `try_borrow_scalar` sıfır-klonlu yollarını koru.
6. **Doğrulama, Benchmark & Kendini Güncelleme:**
   - `cargo test --workspace` ve `cargo clippy --workspace --all-targets -- -D warnings`.
   - Performans etkileyen değişiklikte `cargo run --release -p graph-bench -- --compare-neo4j` ile `%5` regresyon kapısını doğrula ve yeni kuralları bu dosyaya ekle.

## Öğrenilen Kurallar ve Tuzaklar
1. **Float vs. Aralık (`..`) Lookahead (`lexer.rs`):** `.` yalnızca ardından ASCII rakam geliyorsa ondalık nokta olarak tüketilir; `*1..3` ve `xs[1..3]` doğru biçimde `Int, DotDot, Int` olarak ayrışır.
2. **Anahtar Sözcük-Fonksiyon Çakışmaları & `$param` Lexing (`lexer.rs`, `parser.rs`):** `SHOW LABELS` ve `CREATE RANGE INDEX` için `LABELS`/`RANGE` anahtar sözcük olduğunda `labels(n)` ve `range(1, 5)` fonksiyonlarıyla çakışır; `parse_primary` bunları `(` geldiğinde `parse_keyword_function_call` üzerinden normal `FunctionCall` olarak ayrıştırır. `$name` doğrudan `TokenKind::Param(String)` olarak lex'lenerek `$limit`/`$range` gibi parametrelerin anahtar sözcük tablosuna takılması önlenir.
3. **`COUNT`/`COLLECT` Alt Sorgu vs. Map Projection & Debug Yığın Disiplini (`parser.rs`):** `COUNT`/`COLLECT` tanımlayıcı olarak kalır; `(` -> agregasyon, kaçışsız `{` -> `CountSubquery`/`CollectSubquery`, backtick'li `` `count` { .prop } `` -> `MapProjection`. `parse_primary` ve `parse_clause` 64 derinlikli özyineleme içinde olduğundan büyük dalları `parse_ident_primary`/`parse_keyword_function_call` gibi ayrı fonksiyonlara çıkarmak 2 MB debug test yığın taşmasını engeller.
4. **Etki Alanına Göre Bölünmüş `PropertyRangeSeek` Sınır Birleştirme (`plan.rs`):** Aralık koşullarını sıkıştırırken `(property, ScalarDomain::{Bool, Number, String})` grubuna ayır; farklı tip karşılaştırmalarını (`p.age >= 55 AND p.age <= 'zz'`) artık `Filter` içinde bırak ki 0 satır kuralı bozulmasın. `STARTS WITH` önek üst sınırında UTF-16 surrogate aralığını (`0xD800..=0xDFFF -> 0xE000`) atlayarak son `char::MAX` olmayan karakteri artır.
5. **İlişkili Alt Sorgu İfadeleri & Bağımsız/Zincirli `CALL` (`frontend.rs`, `plan.rs`, `executor.rs`):** `PlanExpr::{ExistsSubquery, CountSubquery, CollectSubquery}` içindeki `LogicalPlan`'ı kutula, tüm en alt `SingleRow` yapraklarını (`Union` dalları dahil) `Argument`'e çevir, `contains_aggregate()`/`contains_wildcard()` değerlerini `false` tutarken tüm dış/iç değişkenleri `referenced_vars()` içine topla. `LogicalPlan::CallProcedure.project_output = (idx + 1 == total)` ile bağımsız `CALL db.stats()` doğrudan `QueryResult` üretirken zincirli `CALL ... RETURN ...` `BindingValue::Node(NodeId)` olarak sıfır klonla akar.
6. **Akışlı Ziyaretçi, `LIMIT` Pushdown & Streaming Agregasyon (`plan.rs`, `executor.rs`):** `visit_plan` içinde `emit: &mut dyn FnMut(&mut ExecRow, &mut ExecCtx<'_>) -> Result<ControlFlow<()>>` kullanmak hem monomorphization özyineleme sınırını hem `ExecCtx` çakışan mutable borrow'larını çözer. `GroupKeyStore::SingleKey` + `FastHasher` + 1-girişli `(NodeId, group_idx)` önbelleği + `CountDistinctSet::{Nodes, Edges}` `WITH + Aggregation`'ı ~4.8x; lazy `UNWIND range(...)` + `early_limit` `UNWIND ... LIMIT 50`'yi ~4.8x; filtre füzyonu + `LIMIT` pushdown `Filtered MATCH WHERE`'i ~41x hızlandırdı.
7. **Sarmalayıcı Testlerde Trait Gölgeleme (`tests/`):** `InMemoryGraphStore`'un inherent `create_property_index`/`drop_property_index` metodları `Result` dönmediğinden `CountingStore` gibi test sarmalayıcıları delege ederken açıkça `GraphStore::create_property_index(&mut self.inner, ...)` çağırmalıdır.
8. **Workspace Lint & MSRV (`1.78`) Disiplini:** `unwrap_used = "deny"`, `expect_used = "deny"`, `panic_in_result_fn = "warn"` ve `missing_debug_implementations = "warn"` kuralları + MSRV `1.78` korunur.
9. **Transaction Yan Tümcesi Sınırları (`parser.rs`, `frontend.rs`):** `BEGIN`/`COMMIT`/`ROLLBACK [TRANSACTION]` yan tümcelerini `parse_branch_clauses` içinde `block_context.is_some()` olduğunda (`EXISTS`/`COUNT`/`COLLECT`/`CALL` alt sorguları) ve `FOREACH` içinde ayrıştırma anında reddet; `frontend.rs` içinde `total != 1` denetimiyle başka yan tümcelerle birleştirilmesini engelle.
10. **Sıfır-Tahsisli `algo.knn` Skorlama (`algo.rs`):** `exec_knn` içinde `PropertyValue::List` gömülerini doğrudan `for_each_node_with_label` / `for_each_node_id` ziyaretçilerinde skorla ve en kötü adayı tepede tutan `k` boyutlu sınırlı `BinaryHeap` (eşitlikte `NodeId` kırıcı) kullanarak düğüm başına `Vec<f64>` tahsisinden kaçın.
11. **Çalışma Zamanı `PropertyIndexJoin`, `UNWIND` Batch Fast Path & Örtük WAL Transaction'ı (`plan.rs`, `executor.rs`):**
    - `UNWIND $rows AS r MATCH (a:Label {key: r[0]}) ...` ve ilişkili `OPTIONAL MATCH (b:Label {key: a.ref})` gibi üst satır değişkenine dayalı eşitlik filtreleri `PropertyIndexJoin` operatörüne derlenir (`Null` ve skaler dışı anahtarlar hata fırlatmadan sessizce 0 satır üretir; `optimize_physical_plan_with_params` içinde `Filter` füzyon koluna düşmemeye dikkat et!).
    - `exec_create` içinde `input_rows.len() > 1` tek düğüm veya bağlı çift-düğüm kenar `CREATE` kalıpları doğrudan `create_nodes_batch` / `create_edges_batch` çağırır (MSRV `1.78` uyumluluğu için `Option::is_none_or` kullanma!).
    - `store.is_wal_enabled() && !store.in_transaction() && plan_needs_implicit_tx(plan)` ile tekil `MERGE`/`SET`/`DELETE` sorguları otomatik olarak tek `sync_data()`'lı ACID transaction'a sarılır (ör. `MERGE ON CREATE SET ...` 4 `fsync` yerine 1 `fsync`), ancak tekil atomik batch `CreateOp` kalıpları `tx.pending_wal` klonlamasından muaf tutulur.
12. **Sıfır-Klonlu `UNWIND $param` (`ParamElem`), Akışlı `CreateOp` & Şema-Sürümlü `plan_template` (`plan.rs`, `eval.rs`, `executor.rs`):**
    - `UNWIND $param AS r`, `items.as_slice()` dilimini `ExecCtx::param_lists`'e ekleyip `ExecRow` klonunu tamamen atlar ve satır ömrü boyunca yalnızca `BindingValue::ParamElem(list_id, elem_idx)` taşır (`materialize_binding`, `eval_index`, `try_borrow_index_key`, `Property`/`HasLabel` null yayılımı ve `AggAccumulator` kolları dahil); sorgu içi ara sonuçlar `materialize_streamable` sonrasında da dilime erişebilsin diye `param_lists` girişi sorgu bitimine kadar canlı kalır ve aynı slice pointer için tekilleştirilir.
    - Üst-düzey `PhysicalPlan::CreateOp { input, patterns }` (`is_streamable(input)`) akışlı `visit_plan` ile ara `Vec<ExecRow>` ve `ExecRow::clone()` oluşturmadan doğrudan `create_nodes_batch` / `create_edges_batch` batch'i kurar.
    - `QueryEngine::plan_template(&store, &prepared)` yalnızca indeks/kısıt `schema_version`'ına bağlı tekrar kullanılabilir `PhysicalPlan` (ve `PropertyIndexSeek { value_param }` / `resolve_seek_value`) üretir; parametreli `SKIP`/`LIMIT` veya aralık-indeks `$param` koşulu bulunduğunda `template_blocked` bayrağıyla `Ok(None)` dönerek yanlış `early_limit`/`PropertyRangeSeek` önbelleklemesini engeller. `PropertyIndexJoin` içinde `try_borrow_index_key` yalnızca `'a` (`store`/`expr`/`params`/`param_lists`) ödünç aldığından `emit(row, ctx)` borrow-checker çakışması yaratmaz.
