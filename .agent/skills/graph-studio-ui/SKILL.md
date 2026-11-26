---
name: graph-studio-ui
description: Gömülü sıfır kilitli Graph Studio HTTP sunucusu, REST API ve offline interaktif Web UI geliştirme ve doğrulama kuralları.
---

# Skill: Graph Studio Gömülü Web UI (`graph-studio-ui`)

Bu skill, `crates/graph-studio` içindeki gömülü HTTP sunucusuna, REST JSON API uç noktalarına veya offline interaktif Web UI'a yeni özellik eklerken uyulması gereken mimari kuralları ve doğrulama adımlarını tanımlar.

## Ne Zaman Kullanılır?
- Graph Studio Web UI'ına yeni görselleştirme, sekme, hazır Cypher sorgusu veya denetçi (inspector) özelliği eklerken.
- `/api/*` REST uç noktalarını genişletirken veya yanıt şemasını değiştirirken.
- `graph-studio` CLI bayraklarını veya demo veri setini güncellerken.

## Gerçek Dosya Haritası ve Semboller
- `crates/graph-studio/Cargo.toml` — Bağımlılıklar (`tiny_http`, `clap`, `serde`, `serde_json`, `graph-*`; testlerde `ureq`, `tempfile`).
- `crates/graph-studio/src/lib.rs` — Kök dışa aktarımlar (`CliArgs`, `FsyncArg`, `StudioApp`, `StudioServer`, `RunningStudioServer`, `seed_demo_graph`).
- `crates/graph-studio/src/main.rs` — `CliArgs::parse()` ikili giriş noktası ve başlangıç bilgisi.
- `crates/graph-studio/src/cli.rs` — `--host` (`127.0.0.1`), `--port` (`7475`), `--db <PATH>`, `--fsync <on|off>`, `--seed-demo`, `--baseline-path` (`benchmarks/baseline.json`).
- `crates/graph-studio/src/server.rs` — Sıfır kilitli `StudioServer` (tek döngüde `tiny_http::Server` + `&mut StudioApp`) ve `mpsc::channel` ile temiz kapanan `RunningStudioServer`.
- `crates/graph-studio/src/api.rs` — `StudioApp` (`handle_request`), gömülü statik varlıklar (`include_str!`), çoklu Cypher ayırıcı, özyinelemeli alt graf (`EvalValue::{Node,Edge,Path,Map,List}`) + indüklenen kenar çıkarıcı ve tüm `/api/*` rotaları.
- `crates/graph-studio/src/demo.rs` — `seed_demo_graph` (32 düğüm, 54 kenar; `:Person`, `:Company`, `:Technology`, `:City`, `:Movie`).
- `crates/graph-studio/static/index.html` — Semantik SPA yerleşimi (üst çubuk, sol kenar çubuğu, Cypher editörü, 5 sonuç sekmesi).
- `crates/graph-studio/static/styles.css` — Koyu (varsayılan) ve açık tema değişkenleri, yanıt veren ızgara ve bileşen stilleri.
- `crates/graph-studio/static/app.js` — `GraphViewport` HiDPI force-directed Canvas motoru (Coulomb itme, Hooke yayı, sürükleme/pan/zoom/fit/pause, paralel eğri oklar, self-loop, Inspector çekmecesi), sıralanabilir Tablo, renklendirilmiş `EXPLAIN`, JSON kopyalama ve Neo4j Benchmark log-ölçekli karşılaştırma çubukları.
- `crates/graph-studio/tests/studio_api.rs` — Gerçek geçici portlu `tiny_http` + `ureq` uçtan uca API testleri.

## Değişmez Mimari Kurallar
1. **Sıfır Kilit Disiplini:** `StudioServer` istekleri tek iş parçacığında `StudioApp` (`&mut InMemoryGraphStore`) üzerinde sırayla işler. `Arc<Mutex<...>>` veya `Arc<RwLock<...>>` eklemek **YASAKTIR**. Test sunucusunu durdurmak için yalnızca `std::sync::mpsc::channel` + `recv_timeout` kullan.
2. **Sıfır Harici CDN Bağımlılığı:** `static/{index.html,styles.css,app.js}` tamamen tek ikiliye (`include_str!`) gömülü ve %100 offline çalışır; harici font, JS veya CSS URL'si ekleme (entegrasyon testi bunu doğrular).
3. **Sıfır `unwrap()` / `expect()` / `unsafe`:** Tüm JSON ayrıştırma, HTTP istek gövdesi okuma ve `QueryEngine` hataları düzgün `400`/`404`/`500` JSON yanıtlarına dönüştürülür.
4. **Hata ve Çökme İzolasyonu:** Geçersiz Cypher veya eksik parametreler sunucuyu asla düşürmez; `{ "ok": false, "error": "..." }` ile `400 Bad Request` döner.

## REST API Sözleşmesi
- `GET /`, `GET /styles.css`, `GET /app.js` — Gömülü Web UI varlıkları.
- `GET /api/health` — `{ status, version }`.
- `GET /api/overview` — Canlı düğüm/kenar sayıları, etiketler, ilişki tipleri, ikincil indeksler, WAL/fsync durumu ve ilk 150 düğüm + aralarındaki kenarlar.
- `POST /api/query` — `{ cypher }` -> `{ ok, columns, rows, graph: { nodes, edges }, stats, elapsed_us, table, plan }`.
- `POST /api/explain` — `{ cypher }` -> `{ ok, plan }`.
- `POST /api/indexes` / `DELETE /api/indexes` — `{ label, property }` ikincil indeks yönetimi.
- `POST /api/seed` / `POST /api/clear` / `POST /api/flush` — Demo graf yükleme, temizleme ve WAL flush.
- `GET /api/benchmarks` — `baseline.json` + kardeş `BENCHMARK_LOG.md` içindeki son canlı Neo4j kıyaslaması.

## Doğrulama Adımları
1. `node --check crates/graph-studio/static/app.js` — JS sözdizimi kontrolü.
2. `cargo test -p graph-studio` ve `cargo clippy -p graph-studio --all-targets -- -D warnings`.
3. Canlı görsel kontrol: `cargo run --release -p graph-studio -- --port 7475 --seed-demo` başlatıp tarayıcıda graf tuvali, Cypher sorguları, `EXPLAIN`, indeks oluşturma, tema geçişi ve Benchmark sekmesini sıfır konsol hatasıyla doğrula.

## Öğrenilen Kurallar ve Tuzaklar
1. **Paralel Kenarlar ve Self-Loop Çizimi (`static/app.js`):** İki düğüm arasındaki ters yönlü veya çoklu kenarların üst üste binmemesi için grup indeksine göre karesel Bézier (`quadraticCurveTo`) yay ofseti, self-loop için tepe dairesel döngüsü uygulanır.
2. **İndüklenen Kenar Çıkarımı (`src/api.rs`):** Yalnızca düğüm döndüren sorgularda (ör. `MATCH (n:Person) RETURN n`) graf görünümünün bağlantısız noktalara dönüşmemesi için sonuçtaki düğümler arasındaki kenarlar `GraphStore::for_each_neighbor` ile otomatik eklenir.
3. **Kısmi `BENCHMARK_LOG.md` Eşlemesi (`src/api.rs`):** `/api/benchmarks` uç noktası `baseline.json`'daki güncel değerleri (21 senaryo, `Cypher Advanced` grubu dahil) okur ve kardeş `BENCHMARK_LOG.md` dosyasındaki en son Neo4j satırlarıyla birleştirerek log-ölçekli karşılaştırma çubuklarını doldurur; dosya yoksa çökmeden `{ "available": false }` döner.
4. **HTML `[hidden]` Önceliği ve İstek Tekilleştirme (`static/styles.css`, `static/app.js`):** Flex/grid konteynerlerde `[hidden]` özniteliğinin ezilmemesi için `[hidden] { display: none !important; }` kuralını global tut; `state.queryInFlight` kilidi ile hazır sorgu tıklamalarında çift/iptal edilen `fetch` çağrılarını önle; yalnızca skaler dönen sorgularda Graph sekmesi sayacını `0N · 0E` olarak sıfırla.
