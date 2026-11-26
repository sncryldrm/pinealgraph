# AGENTS.md — Proje Anayasası

Bu belge, `rust-graph-db` deposunda çalışan tüm insan geliştiricilerin ve otonom ajanların uymak zorunda olduğu bağlayıcı mimari kuralları, kalite kapılarını ve sürekli öğrenme prosedürünü tanımlar.

---

## 1. Crate Haritası ve Bağımlılık Sınırları

Bağımlılık grafı kesinlikle **tek yönlü ve çevrimsizdir**:

```text
graph-core  <──  graph-storage  <──┐
    ▲                              ├──  graph-cli
    ├──────────  graph-cypher   <──┼──  graph-studio
    └──────────  graph-engine   <──┴──  graph-bench
                   (uses graph-core, graph-cypher)
```

| Crate | Yol | Sorumluluk | İzin Verilen İç Bağımlılıklar |
|---|---|---|---|
| `graph-core` | `crates/graph-core` | `NodeId(u64)`, `EdgeId(u64)`, `Direction`, `PropertyValue`, `Node`, `Edge`, `AdjEntry`, `GraphStore` trait'i, `GraphError` | Yok |
| `graph-storage` | `crates/graph-storage` | In-memory arena/indeks tabanlı property graph deposu, yönlü/yönsüz komşuluk ve label/property indeksleri, CRC32 korumalı WAL (`fsync=on/off`) | `graph-core` |
| `graph-cypher` | `crates/graph-cypher` | Cypher alt kümesi için lexer, recursive-descent parser, AST | `graph-core` |
| `graph-engine` | `crates/graph-engine` | AST -> logical/physical query planner ve `GraphStore` üzerinden çalışan pattern matching executor | `graph-core`, `graph-cypher` (test/dev: `graph-storage`) |
| `graph-cli` | `crates/graph-cli` | İnteraktif Cypher REPL, tek-sorgu CLI modu ve uçtan uca kalıcılık/entegrasyon testleri | `graph-core`, `graph-storage`, `graph-cypher`, `graph-engine` |
| `graph-studio` | `crates/graph-studio` | Sıfır kilitli gömülü HTTP sunucu, REST JSON API ve interaktif Web UI (force-directed graf tuvali, Cypher editörü, `EXPLAIN`, indeks & benchmark görünümü) | `graph-core`, `graph-storage`, `graph-cypher`, `graph-engine` |
| `graph-bench` | `crates/graph-bench` | `criterion` mikro/makro benchmark'ları, `bench-runner` (baseline + Neo4j karşılaştırması + `BENCHMARK_LOG.md` yazıcısı) | `graph-core`, `graph-storage`, `graph-cypher`, `graph-engine` |

**Katman İhlali Yasağı:**
- `graph-core` asla depolama, parser veya executor detayına bağımlı olamaz.
- `graph-cypher` depolama veya yürütme mantığı içeremez; yalnızca sözdizimi analizi yapar.
- `graph-engine` doğrudan `graph-storage` iç yapılarına erişemez; yalnızca `graph_core::GraphStore` trait'i üzerinden konuşur.

---

## 2. Sahiplik, Bellek ve Kod Yasakları

1. **Döngüsel Referans ve Pointer Yasağı:**
   - Düğüm ve kenarlar arasında ham pointer (`*const`/`*mut`), yaşam süreli çapraz referans, `Rc<T>`, `Arc<T>` döngüsü veya `RefCell<T>` **KESİNLİKLE YASAKTIR**.
   - Tüm düğüm-kenar ilişkileri yoğun `u64` kimlikleri (`NodeId(u64)`, `EdgeId(u64)`) ve indeksli arena/vektör yapılarıyla temsil edilir.
2. **`unwrap()` ve `expect()` Yasağı:**
   - Tüm workspace crate'lerinde `unwrap()` ve `expect()` kullanımı yasaktır (`[workspace.lints.clippy]` ile `deny` seviyesinde kilitlidir).
   - Hata durumları `graph_core::GraphError` ve `?` operatörüyle yukarı taşınır; testlerde de `Result<(), Box<dyn std::error::Error>>` veya açık pattern matching / `assert!` kullanılır.
3. **Gereksiz Kilit Yasağı:**
   - Gömülü (embedded) çekirdek API `&self` (okuma) ve `&mut self` (yazma) sahipliğiyle çalışır. Gereksiz `Arc<RwLock<...>>` veya `Arc<Mutex<...>>` sarmalamaları **YASAKTIR**.
4. **`unsafe` Yasağı:**
   - `[workspace.lints.rust]` altında `unsafe_code = "forbid"` kuralı geçerlidir.
5. **Test Bütünlüğü:**
   - Hata gizlemek için assertion gevşetmek, başarısız testi `#[ignore]` ile saklamak veya sahte başarı döndürmek yasaktır.

---

## 3. Sürekli Öğrenme Kuralı (Zorunlu Skill Güncelleme)

Bu depo kendi kendini geliştiren bir bilgi tabanı olarak tasarlanmıştır. Tüm ajanlar için **zorunlu kural**:

- Yeni bir alt sistem kurduğunda,
- Yeni bir Cypher özelliği, indeks veya WAL kayıt tipi eklediğinde,
- Kritik bir Rust / borrow-checker / Cypher semantiği / crash-recovery hatasını çözdüğünde,
- Veya ölçülebilir bir performans optimizasyonu yaptığında:

**İlgili `.agent/skills/<skill>/SKILL.md` dosyasını güncellemek veya yeni bir `.agent/skills/<yeni-skill>/SKILL.md` oluşturmak ZORUNDASIN.**

Öğrenilen mimari dersler, tuzaklar, gerçek dosya yolları ve doğrulama komutları tek seferlik sohbet geçmişinde kaybolamaz; doğrudan repoya işlenir.

Mevcut çekirdek skill'ler:
- `.agent/skills/add-cypher-feature/SKILL.md`
- `.agent/skills/storage-and-indexing/SKILL.md`
- `.agent/skills/benchmark-vs-neo4j/SKILL.md`
- `.agent/skills/graph-studio-ui/SKILL.md`

---

## 4. Performans ve Neo4j Kıyaslama Kapısı

1. **Adil Kıyaslama Kuralı:**
   - `rust-graph-db` gömülü (in-process) çalışır; Neo4j ise HTTP/Bolt ağ protokolü üzerinden client-server mimarisinde çalışır.
   - Her kıyaslama raporunda bu mimari fark (ağ/serileştirme ek yükü vs. in-process bellek erişimi) açıkça belirtilmeli; toplu işlem (batch) ve sıcak önbellek (warm-up) koşulları sağlanmalıdır.
2. **%5 Regresyon Kapısı:**
   - Mevcut bir benchmark senaryosunda önceki baseline'a göre **%5'ten fazla performans düşüşü** (`> +5.0%` gecikme artışı veya `< -5.0%` throughput düşüşü) yaratan hiçbir değişiklik, mühendislik gerekçesi `benchmarks/BENCHMARK_LOG.md` içine açıkça yazılıp onaylanmadan **tamamlandı sayılmaz**.
3. **Docker Fallback Kuralı:**
   - Ortamda Docker daemon çalışmıyorsa benchmark aracı çökmez: yerel `criterion` / `bench-runner` baseline sonuçlarını kaydeder, Neo4j adımını uyarı vererek atlar ve tek satırlık çalıştırma komutunu çıktı verir.

---

## 5. Definition of Done (Tamamlanma Kriteri)

Bir görev, PR veya faz ancak aşağıdakilerin **tamamı** doğrulandığında tamamlandı sayılır:

1. `cargo test --workspace` — sıfır hata.
2. `cargo clippy --workspace --all-targets -- -D warnings` — sıfır hata, sıfır uyarı.
3. Kütüphane ve yeni kodda sıfır `unwrap()` / `expect()`, sıfır `Rc`/`RefCell`/gereksiz `Arc<RwLock<...>>`.
4. Davranış veya performans etkileyen değişikliklerde benchmark koşulmuş, `benchmarks/BENCHMARK_LOG.md` güncellenmiş ve %5 regresyon kapısından geçilmiş.
5. İlgili `.agent/skills/*/SKILL.md` dosyaları gerçek dosya yolları, semboller ve yeni öğrenilen kurallarla güncellenmiş.
6. Mimari değişiklik varsa `docs/ARCHITECTURE.md` ve faz takibi için `PLAN.md` güncellenmiş.
