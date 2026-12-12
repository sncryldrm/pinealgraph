---
name: benchmark-vs-neo4j
description: Criterion ve bench-runner ile performans baseline alma, Neo4j ile adil kıyaslama ve %5 regresyon kapısı doğrulama prosedürü.
---

# Skill: Sürekli Benchmark ve Neo4j Kıyaslaması (`benchmark-vs-neo4j`)

Bu skill, `rust-graph-db` için tekrarlanabilir yerel benchmark baseline'ları almayı, Neo4j Community Edition ile mühendislik açısından adil kıyaslama yapmayı ve `benchmarks/BENCHMARK_LOG.md` üzerinden %5 regresyon kapısını denetlemeyi tanımlar.

## Ne Zaman Kullanılır?
- Depolama, indeksleme, WAL, parser, planner, algoritma veya executor katmanında herhangi bir değişiklik yaptıktan sonra.
- Yeni bir faz kapanmadan önce (tüm özellik PR'larında zorunlu).
- Bir performans optimizasyonunun gerçek etkisini doğrularken.

## Gerçek Dosya Haritası ve Semboller
- `Dockerfile` & `.dockerignore` — Multi-stage (`rust:1-slim-bookworm` -> `debian:bookworm-slim`) `rust-graph-db` (`graph-studio`, varsayılan `--fsync on`, non-root `rgdb`, `HEALTHCHECK`, 164 MB) konteyner imajı.
- `bench/neo4j/docker-compose.yml` — Sabit heap (`1G`/`1G`) ve pagecache (`512M`) limitli `neo4j:5-community` konteyneri (`neo4j/benchmarkpass`, 7474/7687, `cypher-shell` healthcheck).
- `bench/docker-compose.compare.yml` — 3 yönlü elma-elma kıyaslama için aynı Docker ortamında yan yana `rust-graph-db` (`rust-graph-db:bench`, port `7476:7475`, `mem_limit: 1536m`, WAL `fsync=on`) + `neo4j` (`neo4j:5-community`, `7474`/`7687`, `mem_limit: 2g`, `1G` heap + `512M` pagecache).
- `crates/graph-bench/benches/graph_benchmarks.rs` — **6 Criterion grubu / 25 mikro-makro benchmark** (`writes`, `updates_and_deletes`, `traversals`, `cypher_advanced`, `graph_algorithms`, `wal_durability`; `[[bench]] name = "graph_benchmarks" harness = false`).
- `crates/graph-bench/src/lib.rs` — Benchmark kütüphane giriş noktası (`rust_http` modülü dahil).
- `crates/graph-bench/src/stats.rs` — R-7 yüzdelikler (`p50_us`, `p95_us`, `p99_us`, `mean_us`), `ops_per_sec`, `% delta` ve `>5.0%` regresyon kapısı (`GateStatus`).
- `crates/graph-bench/src/hardware.rs` — Donanım özeti toplayıcı (CPU, mantıksal çekirdek, RAM, OS/arch, `rustc` sürümü).
- `crates/graph-bench/src/workload.rs` — Deterministik (`StdRng::seed_from_u64(42)`) 10k/61.2k ve 100k/612.2k `Person`/`KNOWS` sentetik graf üreteci + `SyntheticGraph::{shortest_path_pairs, all_shortest_path_pairs, merge_upsert_uids}`.
- `crates/graph-bench/src/scenarios.rs` — `InMemoryGraphStore` (`SyncMode::Fsync`/`Buffered`) ve `QueryEngine` üzerinde **32 senaryoluk / 7 ailelik** gerçek motor koşucusu + `attach_rust_http_metrics`, `run_plugin_and_apoc_scenarios`, `RANGE_INDEX_SEEK_QUERY`, `PREPARED_1HOP_QUERY`, `ALGO_PAGERANK_QUERY`, `ALGO_CONNECTED_COMPONENTS_QUERY`, `ALL_SHORTEST_PATHS_QUERY`, `REDUCE_MAP_PROJECTION_QUERY`, `prepared_1hop_params`, `all_shortest_path_params`, `reduce_map_projection_params`, `run_graph_algorithm_scenarios`, `prepare_wal_compaction_store`, `delete_person_by_uid`.
- `crates/graph-bench/src/neo4j.rs` — `ureq` tabanlı Neo4j 5 HTTP `/db/neo4j/tx/commit` istemcisi (`UNWIND` toplu yazma + şablon başına warm-up + parametreli sorgular + eşleşen `person_age_idx` range indeksi + erişilemezlikte güvenli `Skipped` dönüşü).
- `crates/graph-bench/src/rust_http.rs` — `RustHttpConfig` (varsayılan `5,000` düğüm/kenar chunk boyutu), `RustHttpStatus`, `RustHttpClient` (`encode_person_rows_param`, `encode_edge_rows_param`, `edge_batch_cypher`, `node_batch_cypher`): konteynerdeki `graph-studio` HTTP `/api/query` sunucusunu `compact: true` modunda ve Neo4j ile birebir `5,000`-satırlık tek-`sync_data()` `UNWIND $rows` düğüm/kenar toplu işlemleriyle ölçen istemci.
- `crates/graph-bench/src/report.rs` — `benchmarks/baseline.json` (şema v1) okuyucu/yazıcı, ölçek uyumu koruması (`select_matching_baseline`, `should_save_baseline`) ve `benchmarks/BENCHMARK_LOG.md` günlüğü üreticisi (8 sütunlu ana tablo + 5 sütunlu 3 yönlü Docker HTTP tablosu).
- `crates/graph-bench/src/main.rs` — Clap CLI (`--compare-neo4j`, `--compare-docker-http`, `--rust-http-url`, `--neo4j-url`, `--neo4j-user`, `--neo4j-pass`, `--quick`, `--baseline-path`, `--log-path`, `--no-save-baseline`, `--fail-on-regression`).
- `benchmarks/BENCHMARK_LOG.md` — Tarihli performans günlüğü, donanım özeti, 3 yönlü Docker kıyaslama tablosu ve regresyon kayıtları.
- `benchmarks/baseline.json` — Son onaylı koşunun makine okunur baseline değerleri (**32 senaryo**).

## Standart Senaryo Matrisi (32 Senaryo / 7 Aile)
1. **Writes (6):** Tekil ve toplu (`10k`/`61.2k`, `100k`/`612.2k`) düğüm ve ilişki yazma hızı (`ops/sec`, `p50`/`p95`/`p99`).
2. **Updates & Deletes (2):** Property `SET` ve `DETACH DELETE` hızı.
3. **Traversal & Query (6):** 1-hop, 2-hop, 3-hop, filtreli `MATCH ... WHERE ... LIMIT 100` (`PropertyIndexSeek` + `post_filter` + `early_limit`), `query_range_index_seek` (`PropertyRangeSeek` vs Neo4j Range Index), `query_prepared_1hop` (`PreparedQuery`).
4. **Cypher Advanced (7):** `query_optional_match`, `query_with_aggregation`, `query_unwind_case`, `query_shortest_path`, `query_merge_upsert`, `query_all_shortest_paths` (`$src`/`$dst`), `query_reduce_map_projection` (`$uid`).
5. **Graph Algorithms (2):** `algo_pagerank_10k` (`CALL algo.pageRank`, 10 iterasyon) ve `algo_connected_components_10k` (`CALL algo.connectedComponents`).
6. **WAL Durability (5):** WAL `fsync=on` (`SyncMode::Fsync`) vs `fsync=off` (`SyncMode::Buffered`) tekil ve 10k toplu yazma maliyeti + `wal_compaction_10k` (%80 silinmiş 10k WAL atomik compaction).
7. **Plugin & APOC (4):** `apoc_periodic_iterate_10k`, `udf_hot_loop_100k` (sıfır-klon `ArgRef::Node` UDF), `node_label_disjunction_or` (`:Breaker|Disconnector` `MultiPropertyIndexSeek`), `apoc_dynamic_labels_and_rels` (`apoc.create.addLabels` + `apoc.create.relationship`).

## Adil Kıyaslama Kuralları
- **Mimari Şeffaflık:** `rust-graph-db` gömülü (in-process) çalışır; Neo4j ise HTTP/Bolt ağ protokolü üzerinden client-server olarak çalışır. Raporda bu fark her zaman açıkça ayrıştırılır.
- **Toplu İşlem & Eşit İndeksleme:** Çoklu yazmalarda `UNWIND $rows AS row ...` vs `create_*_batch`; aralık sorgusunda her iki motorda da `(Person, age)` aralık indeksi aktiftir.
- **Şablon Başına Warm-up & Sıralama:** Her ayrı Cypher sorgu şablonu ölçüm öncesi ısıtılır; salt-okunur sorgular mutasyonlu `MERGE` öncesinde çalıştırılır.

## Çalıştırma Komutları

### 1. Criterion Mikro-Benchmark'ları
```bash
# Hızlı doğrulama / smoke koşusu (DAİMA --bench graph_benchmarks belirt!)
cargo bench -p graph-bench --bench graph_benchmarks -- --quick

# Tam Criterion ölçümü (6 grup / 25 benchmark)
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

### 5. 3 Yönlü Docker-vs-Docker Kıyaslama (`in-process` vs `rust-graph-db Docker HTTP` vs `Neo4j 5 CE Docker HTTP`)
```bash
docker build -t rust-graph-db:bench .
/Applications/Docker.app/Contents/Resources/cli-plugins/docker-compose -f bench/docker-compose.compare.yml up -d --wait
cargo run --release -p graph-bench -- --compare-neo4j --compare-docker-http
/Applications/Docker.app/Contents/Resources/cli-plugins/docker-compose -f bench/docker-compose.compare.yml down -v
```

## %5 Regresyon Kapısı
- Önceki baseline'a göre gecikmede `> +5.0%` artış veya throughput'ta `< -5.0%` düşüş tespit edilirse `REGRESSION` olarak işaretlenir (`--fail-on-regression` ile hata kodu döner). Ya regresyon giderilir ya da taban commit SHA (`git diff <base>`) ve Docker-kapalı Criterion ile doğrulanmış mühendislik gerekçesi `benchmarks/BENCHMARK_LOG.md` içine işlenir.

## Öğrenilen Kurallar ve Tuzaklar
1. **Criterion `--bench` Zorunluluğu:** `--quick` bayrağını geçerken mutlaka `--bench graph_benchmarks` kullan; aksi halde Cargo `--quick`'i `libtest`'e iletir.
2. **Teardown / Drop Sapması (`iter_batched` / `iter_custom`):** `InMemoryGraphStore::drop`, `TempDir` silme ve `cypher_merge_upsert_10k` sonrasındaki sentetik düğüm temizliği ölçülen kapatmadan dışarıda tutulmalıdır.
3. **Aralık İndeksi İzolasyon Hijyeni (`scenarios.rs`, `benches/graph_benchmarks.rs`):** `store.create_range_index("Person", "age")` yalnızca sorgu deposu üzerinde `query_range_index_seek` öncesinde kaydedilip (`EXPLAIN` içinde `PropertyRangeSeek` + `[limit=100]` doğrulanarak) `query_merge_upsert` öncesinde düşürülmelidir; böylece yazma, WAL, `SET`/`DELETE` ve `MERGE` senaryoları önceki baseline ile %100 elma-elma kalır.
4. **`PreparedQuery` & Parametreli Sorgu Hijyeni:** `engine.prepare(PREPARED_1HOP_QUERY)` ve `Vec<QueryParams>` listelerini ölçüm döngüsü dışında bir kez hazırla; `explain_prepared` ile `PropertyIndexSeek` seçimini doğrula (`2.4 µs` vs ad-hoc `5.9 µs` = **2.46x** hızlanma; Criterion `2.77 µs` vs `4.49 µs` = **1.62x**).
5. **WAL Compaction Kurulumu (`prepare_wal_compaction_store`):** 10k düğüm + %80 silme kurulumunu `SyncMode::Buffered` + `store.flush()` ile yapıp yalnızca dayanıklı `compact_wal()` süresini ölç ve `bytes_after < bytes_before` doğrula.
6. **Canlı Doğrulanan Faz 3, 5 & 6 Kazançları:** Filtre füzyonu + `LIMIT` pushdown `query_filtered_where`'i **~41x**, streaming agregasyon `query_with_aggregation`'ı **~4.8x**, lazy `UNWIND` `query_unwind_case`'i **~4.8x** hızlandırdı; Faz 6'da `PropertyRangeSeek` canlı Neo4j Range Index karşısında `8.0 µs` vs `2,567 µs` (**370x** tput), 10k/61.2k `algo.pageRank` `4.70 ms`, `algo.connectedComponents` `3.14 ms` elde etti.
7. **Temiz Host & Çapraz Doğrulama Disiplini:** Neo4j başlatmadan önce `cargo build --release -p graph-bench` derle, Docker-kapalı Criterion `--quick` koşusunu sıfır paralel `rustc` ile al, canlı Neo4j koşusundan hemen sonra `down -v` çalıştır ve olası VM/APFS gürültüsünü `git show <base>:benchmarks/baseline.json` + Docker-kapalı koşu + `git diff <base>` ile ayrıştır (asla `git diff HEAD` yazma).
8. **3 Yönlü Docker HTTP Eşitliği (`rust_http.rs`, `report.rs`):** `RustHttpClient`, Neo4j `/db/neo4j/tx/commit` ile birebir eşleşecek şekilde `compact: true` yanıt modu ve `5,000`-satırlık `UNWIND $rows` düğüm (`create_nodes_batch`) + kenar (`PropertyIndexJoin` + `create_edges_batch`) parçaları kullanır; her chunk tek atomik WAL frame'i + tek `sync_data()` ile commitlenir. İkincil 3 yönlü tabloyu daima **5 sütunlu** (`< 6`) tut ki `graph-studio::api::load_neo4j_comparison_from_log` yalnızca 8 sütunlu ana tablodan Neo4j metriklerini okusun; konteyner portunu `7476:7475` olarak ayırarak yerel Studio `7475` portunu koru.
9. **Canlı Doğrulanan Faz 7 -> Faz 8 3 Yönlü Docker-vs-Docker Sonuçları (`2026-12-06T12:08:30Z`):** `rust-graph-db:bench` (WAL `fsync=on`, `1536m`) aynı Docker HTTP yolunda `Neo4j 5.26.33` (`1G` heap / `512M` pagecache, `2g`) karşısında **20 doğrudan senaryonun 20'sini de kazandı** (`1.57x`–`21.51x`).
10. **Canlı Doğrulanan Faz 9 Maksimum Optimizasyon Geçişi (`2026-12-06T13:06:16Z`):** Small-Set `NodeIdSet` + `FastHashMap`, 256 KiB WAL tamponu, `UNWIND $param` sıfır-klon `ParamElem` + `try_borrow_index_key`, akışlı `CreateOp`, şema-sürümlü `plan_template` + `StudioApp` şablon plan önbelleği, Keep-Alive kanal/tampon yeniden kullanımı ve `[profile.release] lto = "fat"` ile:
    - **Gömülü (In-Process) Rekorları (`1 PASS`, `27 IMPROVED`, `0 REGRESSION`):** `Batch Node 10k` **`35.79M ops/s` (`+261.10%`)**, `Batch Node 100k` **`21.38M ops/s` (`+153.94%`)**, `Batch Edge 61.2k` **`25.19M ops/s` (`+95.65%`)**, `Batch Edge 612.2k` **`15.78M ops/s` (`+62.33%`)**, `Single Node` **`8.25M ops/s` (`+84.46%`)**, `Single Edge` **`19.87M ops/s` (`+94.48%`)**, `Property SET` **`10.97M ops/s` (`+107.02%`)**, `Prepared 1-Hop` **`404.3k ops/s` (`2.5 µs` p50, `+109.03%`)**, `WAL Single (fsync=off)` **`6.81M ops/s` (`+250.33%`)**, `WAL Batch 10k (fsync=off)` **`10.38M ops/s` (`+193.48%`)**, `PageRank 10k` **`174.0 ops/s` (`+50.91%`)**, `Connected Components` **`295.3 ops/s` (`+67.20%`)**. (Docker-kapalı Criterion `--quick` tüm kazançları doğruladı: `writes/batch_nodes_10k` `-70.65%` / `29.32 Melem/s`, `wal_batch_10k_fsync_off` `-55.81%`).
    - **Docker HTTP (`rust-graph-db:bench`) Sorgu Atılımı (`132–170 µs` p50 okumalar; 20 doğrudan senaryonun 19'unu kazandı):** Faz 8'e kıyasla `WITH + Aggregation` **`165.4 -> 1.7k ops/s` (`576.1 µs` p50, `10.3x` öz-hızlanma, `9.19x` vs Neo4j)**, `OPTIONAL MATCH` **`944.9 -> 7.1k ops/s` (`134.0 µs`, `7.5x` öz-hızlanma, `18.18x`)**, `shortestPath` **`1.9k -> 6.9k ops/s` (`138.9 µs`, `11.53x`)**, `3-Hop` **`162.3 µs` (`14.37x`)**, `Range Index Seek` **`148.4 µs` (`15.96x`)**, `Filtered WHERE` **`169.5 µs` (`16.31x`)**, `1-Hop` **`153.7 µs` (`13.88x`)**, `Single Node` **`360.8 µs` (`20.11x` tput / `21.17x` p50)**, `Batch Node 10k` **`336.6k ops/s` (`11.83x`)**, `Batch Edge 61.2k` **`411.3k ops/s` (`11.71x`)**. (Not: Tek örneklemli `100k`/`612.2k` Docker HTTP yazmalarında VirtioFS `fsync` oynaklığı `1.29x`/`0.84x` dalgalanması yaratabilir; aynı ikilide `10k`/`61.2k` Docker HTTP ve gömülü `100k`/`612.2k` çok daha hızlıdır.)
11. **Faz 10–15 Plugin SDK, APOC & `Connected Components` İyileştirmesi (`2026-12-06T21:43:19Z`, 32 Senaryo):** `apoc.periodic.iterate` **287.0k ops/s** (10k), `:Breaker|Disconnector` `MultiPropertyIndexSeek` **735.2k ops/s** (`1.4 µs` p50), sıfır-klon `ArgRef` UDF döngüsü **~202 ns/çağrı**; `exec_call_procedure` satır tamponu reuse + tek yönlü `Direction::Outgoing` union-find ile `algo.connectedComponents` **`2,328 µs` (`418.5 ops/s`, `+41.75%` ek hızlanma)** elde etti.
