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

## İlgili Dosyalar
- `bench/neo4j/docker-compose.yml` — Sabit heap ve pagecache limitli Neo4j 5 Community Edition konteyneri.
- `crates/graph-bench/benches/` — `criterion` mikro/makro benchmark'ları.
- `crates/graph-bench/src/` — `bench-runner` ikili aracı (senaryo koşucusu, Neo4j istemcisi, istatistik & `% delta` hesaplayıcı, markdown log yazıcısı).
- `benchmarks/BENCHMARK_LOG.md` — Tarihli performans günlüğü ve regresyon kayıtları.
- `benchmarks/baseline.json` — Bir önceki onaylı koşunun makine okunur baseline değerleri.

## Standart Senaryo Matrisi
Her koşu en az şu senaryoları kapsar:
1. Tekil ve toplu (`10k`, `100k`) düğüm ve ilişki yazma hızı (`ops/sec`, `p50`/`p95`/`p99`).
2. Property `SET` (güncelleme) ve `DELETE` hızı.
3. 1-hop, 2-hop, 3-hop ve filtreli `MATCH ... WHERE ... RETURN` traversal gecikmesi.
4. WAL `fsync=on` (dayanıklı) vs `fsync=off` (buffered) yazma maliyeti.

## Adil Kıyaslama Kuralları
- **Mimari Şeffaflık:** `rust-graph-db` gömülü (in-process) çalışır; Neo4j ise HTTP/Bolt ağ protokolü üzerinden client-server olarak çalışır. Raporda bu fark (loopback TCP + JSON/Bolt serileştirme + JVM katmanı vs. in-process bellek erişimi) her zaman açıkça ayrıştırılır.
- **Toplu İşlem (Batching):** Çoklu yazma senaryolarında Neo4j'ye tek tek HTTP isteği atmak yerine `UNWIND $rows AS row ...` tabanlı batch transaction kullanılır; bizim motorda da `create_nodes_batch` / `create_edges_batch` kullanılır.
- **Sıcak Önbellek (Warm-up):** Ölçüm başlamadan önce hem bizim motor hem Neo4j üzerinde ısınma turları koşturulur.
- **Tekrarlanabilir Ortam:** Neo4j konteyneri sabit bellek ayarlarıyla (`NEO4J_server_memory_heap_initial__size`, `max__size`, `pagecache_size`) ayağa kaldırılır ve her koşu öncesi test verisi temizlenir.

## Çalıştırma Komutları

### 1. Criterion Mikro-Benchmark'ları
```bash
cargo bench -p graph-bench
```

### 2. Tam Karşılaştırmalı Koşu (Neo4j varsa kıyaslar, Docker yoksa güvenle atlar)
```bash
cargo run --release -p graph-bench -- --compare-neo4j
```

### 3. Neo4j Konteynerini Manuel Başlatıp Kıyaslama (Docker mevcut ortamda)
```bash
docker compose -f bench/neo4j/docker-compose.yml up -d && cargo run --release -p graph-bench -- --compare-neo4j
```

## Docker Yoksa Beklenen Davranış
- `bench-runner` asla çökmez.
- Yerel `rust-graph-db` senaryolarını eksiksiz ölçer, `benchmarks/BENCHMARK_LOG.md` ve baseline dosyasını günceller.
- Neo4j sütununu `SKIPPED (Docker/Neo4j unreachable)` olarak işaretler, uyarı basar ve kullanıcının Neo4j ile tekrar çalıştırması için tek satırlık komutu yazdırır.

## %5 Regresyon Kapısı
- Önceki baseline'a göre gecikmede `> +5.0%` artış veya throughput'ta `< -5.0%` düşüş tespit edilirse `bench-runner` bunu `REGRESSION` olarak vurgular.
- Bu durumda ya regresyon giderilir ya da zorunlu mühendislik gerekçesi (ör. yeni güvenlik/dayanıklılık garantisi) `benchmarks/BENCHMARK_LOG.md` içine yazılıp onay alınır.

## Kendini Güncelleme (Zorunlu)
- Yeni benchmark senaryosu eklendiğinde, Neo4j sürümü/ayarları değiştiğinde veya ölçüm varyansını azaltan yeni bir pratik keşfedildiğinde bu `SKILL.md` dosyasını güncelle.

## Öğrenilen Kurallar ve Tuzaklar
- *(İlk gerçek baseline koşusu sonrası donanım/varyans notları ve gerçek CLI bayrakları buraya işlenecektir.)*
