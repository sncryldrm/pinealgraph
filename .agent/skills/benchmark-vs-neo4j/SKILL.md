---
name: benchmark-vs-neo4j
description: Criterion ve bench-runner ile performans baseline alma, Neo4j ile adil kıyaslama ve %5 regresyon kapısı doğrulama prosedürü.
---

# Skill: Sürekli Benchmark ve Neo4j Kıyaslaması (`benchmark-vs-neo4j`)

Bu skill, `rust-graph-db` için tekrarlanabilir yerel benchmark baseline'ları almayı, Neo4j Community Edition ile mühendislik açısından adil kıyaslama yapmayı ve `benchmarks/BENCHMARK_LOG.md` üzerinden %5 regresyon kapısını denetlemeyi tanımlar.

## Ne Zaman Kullanılır?
- Depolama, indeksleme, WAL, parser, planner veya executor katmanında herhangi bir değişiklik yaptıktan sonra.
- Yeni bir faz kapanmadan önce (tüm özellik PR'larında zorunlu).
- Bir performans optimizasyonunun gerçek etkisini doğrularken.

## Gerçek Dosya Haritası ve Semboller
- `bench/neo4j/docker-compose.yml` — Sabit heap (`1G`/`1G`) ve pagecache (`512M`) limitli `neo4j:5-community` konteyneri (`neo4j/benchmarkpass`, 7474/7687, `cypher-shell` healthcheck).
- `crates/graph-bench/benches/graph_benchmarks.rs` — **5 Criterion grubu / 18 mikro-makro benchmark** (`writes`, `updates_and_deletes`, `traversals`, `cypher_advanced`, `wal_durability`; `[[bench]] name = "graph_benchmarks" harness = false`).
- `crates/graph-bench/src/lib.rs` — Benchmark kütüphane giriş noktası.
- `crates/graph-bench/src/stats.rs` — R-7 yüzdelikler (`p50_us`, `p95_us`, `p99_us`, `mean_us`), `ops_per_sec`, `% delta` ve `>5.0%` regresyon kapısı (`GateStatus`).
- `crates/graph-bench/src/hardware.rs` — Donanım özeti toplayıcı (CPU, mantıksal çekirdek, RAM, OS/arch, `rustc` sürümü).
- `crates/graph-bench/src/workload.rs` — Deterministik (`StdRng::seed_from_u64(42)`) 10k/61.2k ve 100k/612.2k `Person`/`KNOWS` sentetik graf üreteci + `SyntheticGraph::shortest_path_pairs` ve `SyntheticGraph::merge_upsert_uids`.
- `crates/graph-bench/src/scenarios.rs` — `InMemoryGraphStore` (`SyncMode::Fsync`/`Buffered`) ve `QueryEngine` üzerinde **21 senaryoluk** gerçek motor koşucusu + `delete_person_by_uid`.
- `crates/graph-bench/src/neo4j.rs` — `ureq` tabanlı Neo4j 5 HTTP `/db/neo4j/tx/commit` istemcisi (`UNWIND` toplu yazma + şablon başına warm-up + erişilemezlikte güvenli `Skipped` dönüşü).
- `crates/graph-bench/src/report.rs` — `benchmarks/baseline.json` (şema v1) okuyucu/yazıcı, ölçek uyumu koruması (`select_matching_baseline`, `should_save_baseline`) ve `benchmarks/BENCHMARK_LOG.md` günlüğü üreticisi.
- `crates/graph-bench/src/main.rs` — Clap CLI (`--compare-neo4j`, `--neo4j-url`, `--neo4j-user`, `--neo4j-pass`, `--quick`, `--baseline-path`, `--log-path`, `--no-save-baseline`, `--fail-on-regression`).
- `benchmarks/BENCHMARK_LOG.md` — Tarihli performans günlüğü, donanım özeti ve regresyon kayıtları.
- `benchmarks/baseline.json` — Son onaylı koşunun makine okunur baseline değerleri (**21 senaryo**).

## Standart Senaryo Matrisi (21 Senaryo / 5 Aile)
1. **Writes (6):** Tekil ve toplu (`10k`/`61.2k`, `100k`/`612.2k`) düğüm ve ilişki yazma hızı (`ops/sec`, `p50`/`p95`/`p99`).
2. **Updates & Deletes (2):** Property `SET` ve `DETACH DELETE` hızı.
3. **Traversal & Query (4):** 1-hop, 2-hop, 3-hop ve filtreli `MATCH ... WHERE ... RETURN ... LIMIT 100` (`PropertyIndexSeek` + `post_filter` + `early_limit` pushdown).
4. **Advanced Cypher (5):** `query_optional_match` (`OPTIONAL MATCH` + `COALESCE`), `query_with_aggregation` (`WITH` + `COUNT`/`AVG` + `ORDER BY` + `LIMIT`), `query_unwind_case` (`UNWIND` + `CASE`), `query_shortest_path` (`shortestPath` BFS), `query_merge_upsert` (`MERGE` + `ON CREATE`/`ON MATCH`).
5. **WAL Durability (4):** WAL `fsync=on` (`SyncMode::Fsync`) vs `fsync=off` (`SyncMode::Buffered`) tekil ve 10k toplu yazma maliyeti.

## Adil Kıyaslama Kuralları
- **Mimari Şeffaflık:** `rust-graph-db` gömülü (in-process) çalışır; Neo4j ise HTTP/Bolt ağ protokolü üzerinden client-server olarak çalışır. Raporda bu fark (loopback TCP + JSON/Bolt serileştirme + JVM katmanı vs. in-process bellek erişimi) her zaman açıkça ayrıştırılır.
- **Toplu İşlem (Batching):** Çoklu yazma senaryolarında Neo4j'ye tek tek HTTP isteği atmak yerine `UNWIND $rows AS row ...` tabanlı batch transaction kullanılır; bizim motorda da `create_nodes_batch` / `create_edges_batch` kullanılır.
- **Şablon Başına Warm-up:** Ölçüm başlamadan önce hem bizim motor hem Neo4j üzerinde her farklı Cypher sorgu şablonu için ısınma turları koşturulur (soğuk sorgu plan derleme dikenlerini önlemek için).
- **Tekrarlanabilir Ortam:** Neo4j konteyneri sabit bellek ayarlarıyla (`1G` heap, `512M` pagecache) ayağa kaldırılır ve her koşu öncesi test verisi temizlenir.

## Çalıştırma Komutları

### 1. Criterion Mikro-Benchmark'ları
```bash
# Hızlı doğrulama / smoke koşusu (DAİMA --bench graph_benchmarks belirt!)
cargo bench -p graph-bench --bench graph_benchmarks -- --quick

# Tam Criterion ölçümü (5 grup / 18 benchmark)
cargo bench -p graph-bench --bench graph_benchmarks
```

### 2. Tam Karşılaştırmalı Koşu (Neo4j varsa kıyaslar, Docker yoksa güvenle atlar)
```bash
cargo run --release -p graph-bench -- --compare-neo4j
```

### 3. Regresyon Kapısı Zorunlu CI Modu (regresyonda sıfır dışı çıkış kodu)
```bash
cargo run --release -p graph-bench -- --compare-neo4j --fail-on-regression
```

### 4. Neo4j Konteynerini Başlatıp Kıyaslama (Docker mevcut ortamda)
```bash
docker compose -f bench/neo4j/docker-compose.yml up -d && cargo run --release -p graph-bench -- --compare-neo4j
# macOS non-login shell'de docker compose eklentisi bulunamazsa:
/Applications/Docker.app/Contents/Resources/cli-plugins/docker-compose -f bench/neo4j/docker-compose.yml up -d
# İş bitiminde belleği geri vermek için:
/Applications/Docker.app/Contents/Resources/cli-plugins/docker-compose -f bench/neo4j/docker-compose.yml down -v
```

## Docker Yoksa Beklenen Davranış
- `bench-runner` asla çökmez; yerel `rust-graph-db` senaryolarını eksiksiz ölçer, `benchmarks/BENCHMARK_LOG.md` ve `benchmarks/baseline.json` dosyalarını günceller.
- Neo4j sütununu `SKIPPED` olarak işaretler, uyarı basar ve tek satırlık çalıştırma komutunu yazdırır.

## %5 Regresyon Kapısı
- Önceki baseline'a göre gecikmede `> +5.0%` artış veya throughput'ta `< -5.0%` düşüş tespit edilirse `bench-runner` bunu `REGRESSION` olarak işaretler (`--fail-on-regression` ile hata kodu döner).
- Bu durumda ya regresyon giderilir ya da zorunlu mühendislik gerekçesi `benchmarks/BENCHMARK_LOG.md` içine açıkça yazılıp onaylanır.

## Öğrenilen Kurallar ve Tuzaklar
1. **Criterion `--bench` Zorunluluğu:** `--quick` gibi Criterion bayraklarını geçerken mutlaka `--bench graph_benchmarks` kullan; aksi halde Cargo `--quick` bayrağını `src/lib.rs` üzerindeki `libtest` koşucusuna iletir ve `Unrecognized option: 'quick'` hatası verir.
2. **Teardown / Drop Sapması (`iter_batched` / `iter_custom`):** `crates/graph-bench/benches/graph_benchmarks.rs` içinde `InMemoryGraphStore::drop`, `TempDir` silme ve `cypher_merge_upsert_10k` sonrasındaki sentetik düğüm temizliği ölçülen kapatmadan dışarıda tutulmalıdır (`iter_batched` dönüş değeri, `iter_batched_ref` veya `b.iter_custom` ile). Aksi halde %47–%95 arası sahte yavaşlama sapması oluşur.
3. **Mutasyonlu `MERGE` Warm-Up Hijyeni:** `query_merge_upsert` ısınma turunda tek kullanımlık UID'ler (`node_count + 900_000`) kullanıp ölçüm öncesi temizle; böylece ölçülen `ON CREATE` örnekleri (`node_count + 1_000_000`) gerçekten yeni düğüm oluşturur ve sessizce `ON MATCH` yoluna düşmez.
4. **Şablon Başına Neo4j Plan Warm-Up'ı:** `neo4j.rs` içinde her ayrı Cypher şablonunu ölçüm öncesi `1..=3` kez ısıtmak soğuk Cypher plan derleme sıçramalarını (`35 ms` `p99` -> `4–6 ms` `p99`) gidererek kıyaslamayı çok daha adil kılar.
5. **Canlı Doğrulanan `LIMIT` Pushdown Kazancı:** Faz 3 filtre füzyonu + `LIMIT` erken-durdurma + push-akış optimizasyonu `query_filtered_where` senaryosunu canlı Neo4j 5.26.33 karşısında **40.9x** hızlandırdı (`1000.2 µs` -> `24.3 µs`; Neo4j liderliği `3.5x` -> `104x` throughput), `query_3hop_traversal` senaryosunu **4.2x** (`73.5 µs` -> `18.2 µs`) hızlandırdı.
6. **Ölçek Uyumsuzluğu (`--quick` vs. `full`) Koruması:** `benchmarks/baseline.json` `scale` (`"full"` veya `"quick"`) alanını taşır; `evaluate_scenarios` ölçek uyuşmuyorsa sahte regresyon üretmemek için delta kıyaslamasını atlar ve `--quick` modu mevcut `"full"` baseline dosyasının üzerine yazmaz.
7. **macOS 8 GiB Host'ta Post-Neo4j APFS `fsync` Çekişmesi:** `--compare-neo4j` sırasında Neo4j'nin 100k/612k yazma + `DETACH DELETE` adımı hemen arkasından koşan yerel `WAL fsync=on` ve mikro-yazma ölçümlerinde NVMe/RAM çekişmesi yaratabilir. Gerçek depolama regresyonunu NVMe gürültüsünden ayırmak için Docker kapalı `cargo bench -p graph-bench --bench graph_benchmarks -- --quick` ile çapraz doğrulama yap.
