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

## Etkilenen Katmanlar ve Dosya Yolları
1. **Çekirdek Tipler (gerekirse):** `crates/graph-core/src/value.rs`, `crates/graph-core/src/error.rs`
2. **Lexer:** `crates/graph-cypher/src/lexer.rs` (token tanımı ve tarama)
3. **AST:** `crates/graph-cypher/src/ast.rs` (sözdizimi ağacı düğümleri)
4. **Parser:** `crates/graph-cypher/src/parser.rs` (gramer kuralları, öncelik/precedence, `GraphError::Parse` konum hatası)
5. **Planner:** `crates/graph-engine/src/planner.rs` (logical/physical plan düğümleri, filtre pushdown ve cardinality etkileri)
6. **Executor:** `crates/graph-engine/src/executor.rs` (yürütme ve ifade değerlendirme)
7. **CLI / Entegrasyon Testleri:** `crates/graph-cli/tests/`
8. **Benchmark:** `crates/graph-bench/` ve `benchmarks/BENCHMARK_LOG.md`

## Zorunlu Uygulama Adımları

1. **Sözleşme ve Semantik Tasarım**
   - Cypher üç-değerli mantık (`true`/`false`/`null`) ve tip uyumluluğunu netleştir.
   - `graph-core`'da değişiklik gerekiyorsa geriye dönük uyumlu tut; `unwrap()`/`expect()` kullanma.

2. **Lexer & Tokenlar (`graph-cypher`)**
   - Yeni anahtar sözcükleri büyük/küçük harf duyarsız (case-insensitive) eşle; tanımlayıcı (identifier) olarak kullanılabilmesi gereken bağlamsal kelimelere dikkat et.
   - Her token için `Span { line, column }` doğruluğunu koru.

3. **AST & Parser (`graph-cypher`)**
   - İfade öncelik (operator precedence) sırasını koru: `OR` < `AND` < `NOT` < karşılaştırmalar < toplama/çıkarma < çarpma/bölme/mod < tekli (`-`, `+`) < üye/indeks erişimi.
   - Hatalı sözdiziminde panik atma; açıklayıcı `GraphError::Parse { line, column, message }` döndür.
   - Hem geçerli hem geçersiz girdiler için birim testleri yaz.

4. **Logical/Physical Planner (`graph-engine`)**
   - Yeni AST düğümünü logical ve physical plana dönüştür.
   - `WHERE` ifadeleri yeni operatör içeriyorsa pushdown güvenliğini (hangi değişkenlere bağımlı olduğunu) kontrol et.

5. **Executor (`graph-engine`)**
   - Sadece `graph_core::GraphStore` trait'i üzerinden eriş; `graph-storage` iç detaylarına bağımlı olma.
   - Sıcak döngülerde gereksiz klonlama ve heap tahsisinden kaçın (`for_each_*` kullan).

6. **Doğrulama ve Benchmark**
   - `cargo test --workspace`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - Performansa dokunan bir özellikse `cargo run --release -p graph-bench -- --compare-neo4j` çalıştır ve `%5` regresyon kapısını kontrol et.

7. **Kendini Güncelleme (Zorunlu)**
   - Implementasyon sırasında bulunan gramer çakışmalarını, öncelik inceliklerini veya gerçek dosya/sembol değişikliklerini bu `SKILL.md` dosyasının "Öğrenilen Kurallar ve Tuzaklar" bölümüne ekle.

## Öğrenilen Kurallar ve Tuzaklar
- *(Faz 1/2 implementasyonu tamamlandıkça gerçek dosya yolları, token kuralları ve keşfedilen tuzaklar buraya işlenecektir.)*
