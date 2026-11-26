---
name: benchmark-vs-neo4j
description: Criterion ve bench-runner ile performans baseline alma, Neo4j ile adil kıyaslama ve %5 regresyon kapısı doğrulama prosedürü.
---

# Skill: Sürekli Benchmark ve Neo4j Kıyaslaması (`benchmark-vs-neo4j`)

Bu skill, `rust-graph-db` için tekrarlanabilir yerel benchmark baseline'ları almayı, Neo4j Community Edition ile mühendislik açısından adil kıyaslama yapmayı ve `benchmarks/BENCHMARK_LOG.md` üzerinden %5 regresyon kapısını denetlemeyi tanımlar.

## Ne Zaman Kullanılır?
- Depolama, indeksleme, WAL, parser, planner veya executor katmanında herhangi bir değişiklik yaptıktan sonra.
- Yeni bir faz kapanmadan önce (Faz 2 ve sonrası tüm özellik PR'larında zorunlu).
- Bir performans optimizasyonunun gerçek etkisini doğrularken.

## Gerçek Dosya Haritası ve Semboller
- `bench/neo4j/docker-compose.yml` — Sabit heap (`1G`/`1G`) ve pagecache (`512M`) limitli `neo4j:5-community` konteyneri (`neo4j/benchmarkpass`, 7474/7687, `cypher-shell` healthcheck).
- `crates/graph-bench/benches/graph_benchmarks.rs` — 4 Criterion grubu / 13 mikro-makro benchmark (`[[bench]] name = "graph_benchmarks" harness = false`).
- `crates/graph-bench/src/lib.rs` — Benchmark kütüphane giriş noktası.
- `crates/graph-bench/src/stats.rs` — R-7 yüzdelikler (`p50_us`, `p95_us`, `p99_us`, `mean_us`), `ops_per_sec`, `% delta` ve `>5.0%` regresyon kapısı (`GateStatus`).
- `crates/graph-bench/src/hardware.rs` — Donanım özeti toplayıcı (CPU, mantıksal çekirdek, RAM, OS/arch, `rustc` sürümü).
- `crates/graph-bench/src/workload.rs` — Deterministik (`StdRng::seed_from_u64(42)`) 10k/61.2k ve 100k/612.2k `Person`/`KNOWS` sentetik graf üreteci.
- `crates/graph-bench/src/scenarios.rs` — `InMemoryGraphStore` (`SyncMode::Fsync`/`Buffered`) ve `QueryEngine` üzerinde 16 senaryoluk gerçek motor koşucusu.
- `crates/graph-bench/src/neo4j.rs` — `ureq` tabanlı Neo4j 5 HTTP `/db/neo4j/tx/commit` istemcisi (`UNWIND` toplu yazma + warm-up + erişilemezlikte güvenli `Skipped` dönüşü).
- `crates/graph-bench/src/report.rs` — `benchmarks/baseline.json` (şema v1) okuyucu/yazıcı ve `benchmarks/BENCHMARK_LOG.md` günlüğü üreticisi.
- `crates/graph-bench/src/main.rs` — Clap CLI (`--compare-neo4j`, `--neo4j-url`, `--neo4j-user`, `--neo4j-pass`, `--quick`, `--baseline-path`, `--log-path`, `--no-save-baseline`, `--fail-on-regression`).
- `benchmarks/BENCHMARK_LOG.md` — Tarihli performans günlüğü, donanım özeti ve regresyon kayıtları.
- `benchmarks/baseline.json` — Son onaylı koşunun makine okunur baseline değerleri (16 senaryo).

## Standart Senaryo Matrisi (16 Senaryo)
Her koşu şu 4 senaryo ailesini kapsar:
1. Tekil ve toplu (`10k`/`61.2k`, `100k`/`612.2k`) düğüm ve ilişki yazma hızı (`ops/sec`, `p50`/`p95`/`p99`).
2. Property `SET` (güncelleme) ve `DETACH DELETE` hızı.
3. 1-hop, 2-hop, 3-hop ve filtreli `MATCH ... WHERE ... RETURN ... LIMIT 100` traversal gecikmesi (ikincil indeksli `PropertyIndexSeek` doğrulamalı).
4. WAL `fsync=on` (`SyncMode::Fsync`) vs `fsync=off` (`SyncMode::Buffered`) tekil ve 10k toplu yazma maliyeti.

## Adil Kıyaslama Kuralları
- **Mimari Şeffaflık:** `rust-graph-db` gömülü (in-process) çalışır; Neo4j ise HTTP/Bolt ağ protokolü üzerinden client-server olarak çalışır. Raporda bu fark (loopback TCP + JSON/Bolt serileştirme + JVM katmanı vs. in-process bellek erişimi) her zaman açıkça ayrıştırılır.
- **Toplu İşlem (Batching):** Çoklu yazma senaryolarında Neo4j'ye tek tek HTTP isteği atmak yerine `UNWIND $rows AS row ...` tabanlı batch transaction kullanılır; bizim motorda da `create_nodes_batch` / `create_edges_batch` kullanılır.
- **Sıcak Önbellek (Warm-up):** Ölçüm başlamadan önce hem bizim motor hem Neo4j üzerinde ısınma turları koşturulur.
- **Tekrarlanabilir Ortam:** Neo4j konteyneri sabit bellek ayarlarıyla (`1G` heap, `512M` pagecache) ayağa kaldırılır ve her koşu öncesi test verisi temizlenir.

## Çalıştırma Komutları

### 1. Criterion Mikro-Benchmark'ları
```bash
# Hızlı doğrulama / smoke koşusu (DAİMA --bench graph_benchmarks belirt!)
cargo bench -p graph-bench --bench graph_benchmarks -- --quick

# Tam Criterion ölçümü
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
```

## Docker Yoksa Beklenen Davranış
- `bench-runner` asla çökmez.
- Yerel `rust-graph-db` senaryolarını eksiksiz ölçer, `benchmarks/BENCHMARK_LOG.md` ve `benchmarks/baseline.json` dosyalarını günceller.
- Neo4j sütununu `SKIPPED` olarak işaretler, uyarı basar ve kullanıcının Neo4j ile tekrar çalıştırması için tek satırlık komutu yazdırır.

## %5 Regresyon Kapısı
- Önceki baseline'a göre gecikmede `> +5.0%` artış veya throughput'ta `< -5.0%` düşüş tespit edilirse `bench-runner` bunu `REGRESSION` olarak işaretler (`--fail-on-regression` ile hata kodu döner).
- Bu durumda ya regresyon giderilir ya da zorunlu mühendislik gerekçesi `benchmarks/BENCHMARK_LOG.md` içine açıkça yazılıp onaylanır.

## Kendini Güncelleme (Zorunlu)
- Yeni benchmark senaryosu eklendiğinde, Neo4j sürümü/ayarları değiştiğinde veya ölçüm varyansını azaltan yeni bir pratik keşfedildiğinde bu `SKILL.md` dosyasını güncelle.

## Öğrenilen Kurallar ve Tuzaklar
1. **Criterion `--bench` Zorunluluğu:** `--quick` gibi Criterion bayraklarını geçerken mutlaka `--bench graph_benchmarks` kullan; aksi halde Cargo `--quick` bayrağını `src/lib.rs` üzerindeki `libtest` koşucusuna iletir ve `Unrecognized option: 'quick'` hatası verir.
2. **Teardown / Drop Sapması (`iter_batched`):** `crates/graph-bench/benches/graph_benchmarks.rs` içinde `InMemoryGraphStore::drop` ve `TempDir` silme maliyeti ölçülen kapatmadan dışarıda tutulmalıdır (`iter_batched` içinden `(store, ids)` veya `(dir, store, ids)` döndürerek ya da `iter_batched_ref` kullanarak). Bu yapılmazsa `batch_nodes_10k`, `detach_delete_node` ve `wal_batch_10k_*` ölçümlerinde %47–%95 arası sahte yavaşlama sapması oluşur.
3. **macOS APFS NVMe `fsync` Varyansı:** Tekil `fsync=on` yazmalarında (~1.5–3.0 ms/op) NVMe disk flush titreşimi doğaldır; gerçekçi dayanıklı yazma karşılaştırması için tekil ve 10k toplu `fsync=on` (tek `sync_data()` ~3930x amortizasyon, ~1.44M node/s) senaryoları birlikte değerlendirilmelidir.
4. **Gelecek Optimizasyon Fırsatı (Canlı Neo4j Doğrulaması):** Canlı `Neo4j 5.26.33` kıyaslaması bu hipotezi sayısal olarak doğruladı: `rust-graph-db` 1-hop'ta ~249x (`7.3 µs` vs `1.65 ms`) ve 2-hop'ta ~204x (`17.1 µs` vs `2.20 ms`) öndeyken `query_filtered_where` (`LIMIT 100`) senaryosunda fark 3.5x'e (`1.00 ms` vs `2.02 ms`) düşüyor; çünkü Neo4j `LIMIT 100` sınırında erken dururken bizim motor tüm ~1k `city='Istanbul'` düğümünün (~6k kenar) komşularını tarayıp sonra `SkipLimit` uyguluyor. `LIMIT` erken-durdurma (`early-stop`) optimizasyonunu `Expand` operatörüne itmek en yüksek kaldıraçlı iyileştirmedir.
5. **Ölçek Uyumsuzluğu (`--quick` vs. `full`) Koruması:** `benchmarks/baseline.json` `scale` (`"full"` veya `"quick"`) alanını taşır; `evaluate_scenarios` önceki baseline ile mevcut koşu ölçeği uyuşmuyorsa sahte regresyon üretmemek için delta kıyaslamasını atlar ve `--quick` modu mevcut bir `"full"` baseline dosyasının üzerine yazmaz.
6. **macOS Docker Desktop CLI Eklenti Yolu:** Non-login kabuklarda `docker compose` komutu `unknown command: docker compose` hatası verirse doğrudan `/Applications/Docker.app/Contents/Resources/cli-plugins/docker-compose -f bench/neo4j/docker-compose.yml up -d` kullan (iş bitiminde `down -v` ile bellek geri ver).
7. **8 GiB RAM Host'ta Docker/JVM Gürültüsü:** Docker Desktop Linux VM + Neo4j (`1G` heap + `512M` pagecache) aynı 8 GiB RAM makinede çalışırken gömülü motor ölçümlerinde ~%5–9 arası bellek/CPU çekişmesi gürültüsü oluşabilir. Kod değişikliğine dayalı sıkı ±%5 regresyon doğrulamalarını eşleşen ortam koşullarında (Docker kapalı vs. Docker kapalı veya canlı Neo4j vs. canlı Neo4j) kıyasla.
