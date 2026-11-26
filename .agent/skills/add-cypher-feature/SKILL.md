---
name: add-cypher-feature
description: Standart adımlarla yeni Cypher ifadesi, yan tümcesi veya operatörü ekleme prosedürü.
---

# Skill: Yeni Cypher Özelliği Ekleme (`add-cypher-feature`)

Bu skill, `rust-graph-db` içinde yeni bir Cypher anahtar sözcüğü, ifade (expression), operatör, yan tümce (clause) veya fonksiyon eklerken izlenmesi zorunlu uçtan uca mühendislik akışını tanımlar.

## Ne Zaman Kullanılır?
- Yeni bir Cypher yan tümcesi (`OPTIONAL MATCH`, `WITH`, `MERGE`, `REMOVE`, vb.) eklerken.
- Yeni bir ifade/operatör (`REGEX`, `CASE`, matematiksel fonksiyonlar, agregasyonlar) eklerken.
- Var olan `CREATE`, `MATCH`, `WHERE`, `RETURN`, `SET`, `DELETE` semantiğini genişletirken.

## Gerçek Dosya Haritası ve Semboller
1. **Çekirdek Tipler (gerekirse):**
   - `crates/graph-core/src/value.rs` (`PropertyValue`, `eq_cypher`, `partial_cmp_cypher`, `cmp_order_by`)
   - `crates/graph-core/src/error.rs` (`GraphError::Parse`, `Planning`, `Execution`, `TypeError`)
2. **Lexer (`graph-cypher`):**
   - `crates/graph-cypher/src/lexer.rs` (`Span`, `Token`, `TokenKind`, `Lexer`, `tokenize`)
3. **AST (`graph-cypher`):**
   - `crates/graph-cypher/src/ast.rs` (`Query`, `Clause`, `Pattern`, `NodePattern`, `RelPattern`, `LengthRange`, `SetItem`, `ReturnClause`, `ReturnItem`, `OrderByItem`, `SortDirection`, `Expr`, `UnaryOp`, `BinaryOp`)
4. **Parser (`graph-cypher`):**
   - `crates/graph-cypher/src/parser.rs` (`parse_query`, `MAX_EXPR_DEPTH = 64`)
   - `crates/graph-cypher/src/lib.rs` (root re-exports)
5. **Frontend & Planner (`graph-engine`):**
   - `crates/graph-engine/src/frontend.rs` (`QueryEngine`, `query_to_logical`)
   - `crates/graph-engine/src/plan.rs` (`PlanExpr`, `PlanUnaryOp`, `PlanBinaryOp`, `LogicalPlan`, `PhysicalPlan`, `PhysicalPlan::explain`, `Planner`)
6. **Executor & Sonuçlar (`graph-engine`):**
   - `crates/graph-engine/src/executor.rs` (`ExecutionConfig`, `DEFAULT_MAX_UNBOUNDED_HOPS`, `Executor`)
   - `crates/graph-engine/src/result.rs` (`EvalValue`, `ExecutionStats`, `QueryResult`, `QueryResult::format_table`)
7. **Testler & CLI:**
   - `crates/graph-cypher/src/{lexer,parser}.rs` (birim testleri)
   - `crates/graph-engine/src/stage1_tests.rs` & `crates/graph-engine/tests/engine_integration.rs`
   - `crates/graph-cli/tests/e2e_cli.rs`
8. **Benchmark:**
   - `crates/graph-bench/benches/graph_benchmarks.rs`, `crates/graph-bench/src/` ve `benchmarks/BENCHMARK_LOG.md`

## Zorunlu Uygulama Adımları

1. **Sözleşme ve Semantik Tasarım**
   - Cypher üç-değerli mantık (`true`/`false`/`null`) ve `Int`/`Float` sayısal eşitliğini koru.
   - `graph-core`'da değişiklik gerekiyorsa geriye dönük uyumlu tut; `unwrap()`/`expect()` kullanma.

2. **Lexer & Tokenlar (`crates/graph-cypher/src/lexer.rs`)**
   - Yeni anahtar sözcükleri büyük/küçük harf duyarsız (case-insensitive) eşle; `Span { line, column }` 1-tabanlı koordinatlarını koru.
   - Bağlamsal anahtar sözcüklerin (label, ilişki tipi, property anahtarı, `AS` alias) orijinal kaynak harf büyüklüğünü `RawToken` bayt aralıkları üzerinden koru.

3. **AST & Parser (`crates/graph-cypher/src/{ast,parser}.rs`)**
   - İfade öncelik sırasını (düşükten yükseğe) koru:
     `OR` < `XOR` < `AND` < `NOT` < karşılaştırmalar (`=`, `<>`/`!=`, `<`, `<=`, `>`, `>=`) < yüklemler (`IS [NOT] NULL`, `IN`, `CONTAINS`, `STARTS WITH`, `ENDS WITH`) < `+`/`-` < `*`/`/`/`%` < tekli `-` < son-ek (`.key`, `:Label`) / birincil.
   - Hatalı sözdiziminde panik atma; `GraphError::Parse { line, column, message }` döndür.
   - Yeni özyinelemeli ifade yollarında `MAX_EXPR_DEPTH = 64` derinlik korumasını koru.

4. **Frontend & Planner (`crates/graph-engine/src/{frontend,plan}.rs`)**
   - AST düğümünü `frontend.rs` içinde `LogicalPlan`/`PlanExpr`'e çevir.
   - `Planner` içinde anchor seçim hiyerarşisini (`PropertyIndexSeek` > en düşük `label_count`'lu `LabelScan` > `AllNodesScan`) ve tek-değişkenli filtre pushdown kurallarını güncelle.
   - Yeni `PhysicalPlan` varyantı eklendiyse `PhysicalPlan::explain()` çıktısını da güncelle.

5. **Executor (`crates/graph-engine/src/executor.rs`)**
   - Yalnızca `graph_core::GraphStore` trait'i üzerinden konuş; `graph-storage` iç yapılarına erişme.
   - Çalışma satırlarında hafif `NodeId`/`EdgeId` bağlamalarını koru (sıcak döngüde `Node`/`Edge` klonlama yapma; `MATCH ... SET ... RETURN` sonrası güncel durumu doğrudan `store.get_node`/`get_edge` ile oku).
   - Yerleşik fonksiyon isimlerini (`FunctionCall.name`) büyük/küçük harf duyarsız eşle.

6. **Doğrulama ve Benchmark**
   - `cargo test --workspace`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - Performansa dokunan bir özellikse `cargo run --release -p graph-bench -- --compare-neo4j` çalıştır ve `%5` regresyon kapısını kontrol et.

7. **Kendini Güncelleme (Zorunlu)**
   - Implementasyon sırasında bulunan yeni gramer çakışmalarını, öncelik inceliklerini veya executor tuzaklarını aşağıdaki bölüme ekle.

## Öğrenilen Kurallar ve Tuzaklar
1. **Float vs. Aralık (`..`) Lookahead Tuzağı (`lexer.rs`):** `.` karakteri yalnızca hemen ardından ASCII rakam geliyorsa ondalık nokta olarak tüketilir; aksi halde `*1..3` gibi değişken uzunluklu kalıplar yanlışlıkla `Float(1.)` yerine doğru biçimde `Int(1), DotDot, Int(3)` olarak tokenlanır.
2. **Bağlamsal Anahtar Sözcükler (`lexer.rs`, `parser.rs`):** `:Order`, `:IN`, `n.limit`, `AS count` gibi ifadeler anahtar sözcükleri orijinal büyük/küçük harfiyle kabul eder (`RawToken` bayt dilimi); değişken adları ise `Ident` veya backtick (`` `...` ``) gerektirir.
3. **Özyineleme Derinlik Koruması (`parser.rs`):** Debug derlemelerinde her iç içe ifade ~11 recursive-descent yığın çerçevesi tüketir; `MAX_EXPR_DEPTH = 64` sınırı `parse_expr`, `parse_not` ve `parse_unary` üzerinde stack overflow'u engeller.
4. **AST Şekerlemeleri (`parser.rs`):** Negatif sabitler (`-5`) `Expr::Unary { op: Neg, expr: Literal(Int(5)) }` olarak ayrıştırılır; `n:A:B` yüklemleri `Binary(HasLabel(n, "A"), And, HasLabel(n, "B"))` olarak açılır; `SET n:A:B` birden çok `SetItem::AddLabel` üretir; `COUNT(*)` doğrudan `Expr::CountStar` olur; 8 ilişki oku biçiminin tamamı (`-->`, `<--`, `--`, `<-->`, `-[...]->`, `<-[...]-`, `-[...]-`, `<-[...]->`) birleştirilmiştir ve tek tireli `(a)->(b)` / `min > max` reddedilir.
5. **Çift Yönlü Anchor Genişletme ve Yol Tersleme (`plan.rs`, `executor.rs`):** `Planner` kalıbın kuyruğunu daha seçici bulup oradan başlayabilir ve `Direction::reverse()` ile geriye doğru genişletebilir; `PathSegmentRef::reversed` işareti sayesinde `BindPath` (`p = (...)`) her zaman orijinal kalıp sırasıyla yolu yeniden kurar.
6. **Sıfır-Tahsisli Filtre Birleştirme ve Cypher Semantiği (`executor.rs`):** `Filter` düğümleri `AllNodesScan`/`LabelScan`/`PropertyIndexSeek` içine tek bir yeniden kullanılan çalışma satırıyla birleştirilir. Kenar izomorfizmi (aynı `EdgeId`'yi tek eşleşmede tekrar kullanmama) sabit, değişken uzunluklu ve `CartesianProduct` kalıplarında yığın-güvenli iteratif DFS ile sağlanır. `DistinctKey`, `Int`/`Float`/`-0.0`/`NaN` değerlerini kanonikleştirir; grupsuz `COUNT(*)` boş girişte 1 satır (`[0]`) döndürür; `DELETE` kimlikleri tekilleştirip kenarları düğümlerden önce siler (`DELETE r, n`).
7. **Workspace Lint Disiplini:** `[workspace.lints]` `unwrap_used = "deny"`, `expect_used = "deny"`, `panic_in_result_fn = "warn"` (`-D warnings` altında hata) ve `missing_debug_implementations = "warn"` kurallarını uygular. `Result` dönen fonksiyon ve testlerde `assert!`/`panic!` kullanma; tüm public tiplerde `#[derive(Debug)]` bulundur.
