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
- `crates/graph-bench/benches/graph_benchmarks.rs` — **5 Criterion grubu / 21 mikro-makro benchmark** (`writes`, `updates_and_deletes`, `traversals`, `cypher_advanced`, `wal_durability`; `[[bench]] name = "graph_benchmarks" harness = false`).
- `crates/graph-bench/src/lib.rs` — Benchmark kütüphane giriş noktası.
- `crates/graph-bench/src/stats.rs` — R-7 yüzdelikler (`p50_us`, `p95_us`, `p99_us`, `mean_us`), `ops_per_sec`, `% delta` ve `>5.0%` regresyon kapısı (`GateStatus`).
- `crates/graph-bench/src/hardware.rs` — Donanım özeti toplayıcı (CPU, mantıksal çekirdek, RAM, OS/arch, `rustc` sürümü).
- `crates/graph-bench/src/workload.rs` — Deterministik (`StdRng::seed_from_u64(42)`) 10k/61.2k ve 100k/612.2k `Person`/`KNOWS` sentetik graf üreteci + `SyntheticGraph::{shortest_path_pairs, all_shortest_path_pairs, merge_upsert_uids}`.
- `crates/graph-bench/src/scenarios.rs` — `InMemoryGraphStore` (`SyncMode::Fsync`/`Buffered`) ve `QueryEngine` üzerinde **24 senaryoluk** gerçek motor koşucusu + `ALL_SHORTEST_PATHS_QUERY`, `REDUCE_MAP_PROJECTION_QUERY`, `all_shortest_path_params`, `reduce_map_projection_params`, `prepare_wal_compaction_store`, `delete_person_by_uid`.
- `crates/graph-bench/src/neo4j.rs` — `ureq` tabanlı Neo4j 5 HTTP `/db/neo4j/tx/commit` istemcisi (`UNWIND` toplu yazma + şablon başına warm-up + parametreli sorgular + erişilemezlikte güvenli `Skipped` dönüşü).
- `crates/graph-bench/src/report.rs` — `benchmarks/baseline.json` (şema v1) okuyucu/yazıcı, ölçek uyumu koruması (`select_matching_baseline`, `should_save_baseline`) ve `benchmarks/BENCHMARK_LOG.md` günlüğü üreticisi.
- `crates/graph-bench/src/main.rs` — Clap CLI (`--compare-neo4j`, `--neo4j-url`, `--neo4j-user`, `--neo4j-pass`, `--quick`, `--baseline-path`, `--log-path`, `--no-save-baseline`, `--fail-on-regression`).
- `benchmarks/BENCHMARK_LOG.md` — Tarihli performans günlüğü, donanım özeti ve regresyon kayıtları.
- `benchmarks/baseline.json` — Son onaylı koşunun makine okunur baseline değerleri (**24 senaryo**).

## Standart Senaryo Matrisi (24 Senaryo / 5 Aile)
1. **Writes (6):** Tekil ve toplu (`10k`/`61.2k`, `100k`/`612.2k`) düğüm ve ilişki yazma hızı (`ops/sec`, `p50`/`p95`/`p99`).
2. **Updates & Deletes (2):** Property `SET` ve `DETACH DELETE` hızı.
3. **Traversal & Query (4):** 1-hop, 2-hop, 3-hop ve filtreli `MATCH ... WHERE ... RETURN ... LIMIT 100` (`PropertyIndexSeek` + `post_filter` + `early_limit` pushdown).
4. **Advanced Cypher (7):** `query_optional_match`, `query_with_aggregation` (streaming push agregasyon), `query_unwind_case` (lazy `range` + `early_limit`), `query_shortest_path`, `query_merge_upsert`, `query_all_shortest_paths` (`$src`/`$dst`), `query_reduce_map_projection` (`$uid`).
5. **WAL Durability (5):** WAL `fsync=on` (`SyncMode::Fsync`) vs `fsync=off` (`SyncMode::Buffered`) tekil ve 10k toplu yazma maliyeti + `wal_compaction_10k` (80% silinmiş 10k WAL atomik compaction).

## Adil Kıyaslama Kuralları
- **Mimari Şeffaflık:** `rust-graph-db` gömülü (in-process) çalışır; Neo4j ise HTTP/Bolt ağ protokolü üzerinden client-server olarak çalışır. Raporda bu fark (loopback TCP + JSON/Bolt serileştirme + JVM katmanı vs. in-process bellek erişimi) her zaman açıkça ayrıştırılır.
- **Toplu İşlem (Batching):** Çoklu yazma senaryolarında Neo4j'ye `UNWIND $rows AS row ...` batch transaction, bizim motorda `create_nodes_batch` / `create_edges_batch` kullanılır.
- **Şablon Başına Warm-up & Sıralama:** Her ayrı Cypher sorgu şablonu ölçüm öncesi ısıtılır; salt-okunur sorgular (`allShortestPaths`, `REDUCE + Map Projection`) mutasyonlu `MERGE` senaryosundan *önce* çalıştırılır.
- **Tekrarlanabilir Ortam:** Neo4j konteyneri sabit bellek ayarlarıyla (`1G` heap, `512M` pagecache) ayağa kaldırılır ve her koşu öncesi test verisi temizlenir.

## Çalıştırma Komutları

### 1. Criterion Mikro-Benchmark'ları
```bash
# Hızlı doğrulama / smoke koşusu (DAİMA --bench graph_benchmarks belirt!)
cargo bench -p graph-bench --bench graph_benchmarks -- --quick

# Tam Criterion ölçümü (5 grup / 21 benchmark)
cargo bench -p graph-bench --bench graph_benchmarks
```

### 2. Tam Karşılaştırmalı Koşu (Neo4j varsa kıyaslar, Docker yoksa güvenle atlar)
```bash
cargo run --release -p graph-bench -- --compare-neo4j
```

### 3. Regresyon Kapısı Zorunlu CI Modu
```bash
cargo run --release -p graph-bench -- --compare-neo4j --fail-on-regression
```

### 4. Neo4j Konteynerini Başlatıp Kıyaslama (Docker mevcut ortamda)
```bash
docker compose -f bench/neo4j/docker-compose.yml up -d --wait && cargo run --release -p graph-bench -- --compare-neo4j
# macOS non-login shell'de docker compose eklentisi bulunamazsa:
/Applications/Docker.app/Contents/Resources/cli-plugins/docker-compose -f bench/neo4j/docker-compose.yml up -d --wait
# İş bitiminde belleği geri vermek için:
/Applications/Docker.app/Contents/Resources/cli-plugins/docker-compose -f bench/neo4j/docker-compose.yml down -v
```

## Docker Yoksa Beklenen Davranış
- `bench-runner` asla çökmez; yerel `rust-graph-db` senaryolarını eksiksiz ölçer, `benchmarks/BENCHMARK_LOG.md` ve `benchmarks/baseline.json` dosyalarını günceller; Neo4j sütununu `SKIPPED` işaretleyip tek satırlık komutu yazdırır.

## %5 Regresyon Kapısı
- Önceki baseline'a göre gecikmede `> +5.0%` artış veya throughput'ta `< -5.0%` düşüş tespit edilirse `REGRESSION` olarak işaretlenir (`--fail-on-regression` ile hata kodu döner). Ya regresyon giderilir ya da git ile doğrulanmış mühendislik gerekçesi `benchmarks/BENCHMARK_LOG.md` içine işlenir.

## Öğrenilen Kurallar ve Tuzaklar
1. **Criterion `--bench` Zorunluluğu:** `--quick` bayrağını geçerken mutlaka `--bench graph_benchmarks` kullan; aksi halde Cargo `--quick`'i `libtest`'e iletir.
2. **Teardown / Drop Sapması (`iter_batched` / `iter_custom`):** `InMemoryGraphStore::drop`, `TempDir` silme ve `cypher_merge_upsert_10k` sonrasındaki sentetik düğüm temizliği ölçülen kapatmadan dışarıda tutulmalıdır (`(dir, store, black_box(stats))` döndürerek veya `b.iter_custom` ile).
3. **Parametreli Sorgu & Mutasyonlu `MERGE` Hijyeni:** `Vec<QueryParams>` listelerini ölçüm döngüsü dışında önceden hazırla; salt-okunur senaryoları (`query_all_shortest_paths`, `query_reduce_map_projection`) mutasyonlu `query_merge_upsert` (`ON MATCH SET p.score = 85.0`) öncesinde koştur; `MERGE ON CREATE` ısınmasını tek kullanımlık UID'lerle (`node_count + 900_000`) yapıp ölçüm öncesi temizle.
4. **WAL Compaction Benchmark Kurulumu (`prepare_wal_compaction_store`):** 10k düğümü ekleyip %80'ini (`idx % 5 != 0`, parçalı tombstone + `AdvanceNextIds`) silme kurulumunu `SyncMode::Buffered` + `store.flush()` ile yap ki 8.000 kurulum `fsync`'i beklemeyip yalnızca gerçek `compact_wal()` + `sync_data()` + atomik `rename` süresi ölçülsün; her çalıştırmada `bytes_after < bytes_before` doğrula.
5. **Canlı Doğrulanan Faz 3 & Faz 5 Kazançları:** Filtre füzyonu + `LIMIT` pushdown `query_filtered_where`'i **40.9x** (`1000.2 -> 24.3 -> 22.8 µs`), streaming push agregasyon `query_with_aggregation`'ı **4.4x–4.8x** (`1585.6 -> 359.7 µs`, Neo4j'ye karşı `13.0x`), lazy `UNWIND` `early_limit` `query_unwind_case`'i **4.8x–5.0x** (`66.8 -> 13.6 µs`, Neo4j'ye karşı `104x`) hızlandırdı.
6. **Ölçek Uyumsuzluğu (`--quick` vs. `full`) & `up -d --wait`:** `evaluate_scenarios` ölçek uyuşmazlığında sahte regresyon üretmez ve `--quick` mevcut `"full"` baseline'ı ezmez. `docker-compose ... up -d --wait` healthcheck'i manuel döngüsüz bekler (zsh'de manuel kontrol gerekirse salt-okunur `$status` yerine `$hc_status` kullan).
7. **macOS 8 GiB Host'ta Post-Neo4j APFS/VM Çekişmesi:** `--compare-neo4j` sırasında Neo4j'nin 100k/612k yazma + `DETACH DELETE` adımı hemen arkasından koşan yerel mikro-yazma ve WAL ölçümlerinde NVMe/RAM çekişmesi yaratabilir; gerçek depolama regresyonunu ayırmak için Docker kapalı `cargo bench -p graph-bench --bench graph_benchmarks -- --quick` ile çapraz doğrulama yap.
