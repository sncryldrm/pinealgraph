---
name: graph-studio-ui
description: Gömülü sıfır kilitli Graph Studio HTTP sunucusu, REST API ve offline interaktif Web UI geliştirme ve doğrulama kuralları.
---

# Skill: Graph Studio Gömülü Web UI (`graph-studio-ui`)

Bu skill, `crates/graph-studio` içindeki gömülü HTTP sunucusuna, REST JSON API uç noktalarına veya offline interaktif Web UI'a yeni özellik eklerken uyulması gereken mimari kuralları ve doğrulama adımlarını tanımlar.

## Ne Zaman Kullanılır?
- Graph Studio Web UI'ına yeni görselleştirme, analitik katman (overlay), hazır Cypher sorgusu veya görsel düzenleme özelliği eklerken.
- `/api/*` REST uç noktalarını genişletirken veya yanıt şemasını değiştirirken.
- `graph-studio` CLI bayraklarını veya demo veri setini güncellerken.

## Gerçek Dosya Haritası ve Semboller
- `crates/graph-studio/Cargo.toml` — Bağımlılıklar (`tiny_http`, `clap`, `serde`, `serde_json`, `graph-*`; testlerde `ureq`, `tempfile`).
- `crates/graph-studio/src/lib.rs` — Kök dışa aktarımlar (`CliArgs`, `FsyncArg`, `StudioApp`, `StudioServer`, `RunningStudioServer`, `seed_demo_graph`).
- `crates/graph-studio/src/main.rs` — `CliArgs::parse()` ikili giriş noktası ve başlangıç bilgisi.
- `crates/graph-studio/src/cli.rs` — `--host` (`127.0.0.1`), `--port` (`7475`), `--db <PATH>`, `--fsync <on|off>`, `--seed-demo`, `--baseline-path` (`benchmarks/baseline.json`).
- `crates/graph-studio/src/server.rs` — Sıfır kilitli `StudioServer` (tek döngüde `tiny_http::Server` + `&mut StudioApp`) ve `mpsc::channel` ile temiz kapanan `RunningStudioServer`.
- `crates/graph-studio/src/api.rs` — `StudioApp` (`handle_request`, `parse_query_params`, `json_to_property_value`, `graph_error_to_response`), gömülü statik varlıklar (`include_str!`), `QueryEngine::prepare` tabanlı `/api/query` ve `/api/profile` (`schema_changed` bayrağı dahil), `POST`/`DELETE /api/indexes` (`kind: "exact" | "range"`), `POST`/`DELETE /api/constraints` (`409 Conflict` haritalaması), `POST /api/{explain,compact,seed,clear,flush}` ve `GET /api/{health,overview,benchmarks}` (28 senaryo, `Graph Algorithms` dahil).
- `crates/graph-studio/src/demo.rs` — `seed_demo_graph` (32 düğüm, 54 kenar; `:Person`, `:Company`, `:Technology`, `:City`, `:Movie`).
- `crates/graph-studio/static/index.html` — Semantik SPA yerleşimi (üst çubuk, `Compact WAL`, `? Ref` modalı, `+ Node`/`+ Edge` modalı, `$ Params` çekmecesi, sol `Schema: Indexes & Constraints` paneli, 24 hazır sorgu, Cypher editörü, 5 sonuç sekmesi).
- `crates/graph-studio/static/styles.css` — Koyu (varsayılan) ve açık tema değişkenleri, global `[hidden] { display: none !important; }`, `min-height: 86px` `#params-input`, dar genişlik yanıt veren düzen.
- `crates/graph-studio/static/app.js` — `GraphViewport` (`_nodeRadius`, `mergeGraph`, HiDPI force-directed Canvas, çift tıklamayla 1-hop genişletme, PageRank dinamik boyutlandırma `15px..34px`, Connected Components topluluk renklendirmesi, Triangle ısı haritası, ışıklı Dijkstra/ShortestPath yol vurgusu, yarı saydam kenar etiketi hapları, PNG dışa aktarma), `extractAnalyticsOverlay`, Inspector içi düzenleme/silme, sıralanabilir Tablo + RFC-4180 CSV dışa aktarma, `[rows=N, elapsed_us=T]` & `PropertyRangeSeek` vurgulu `EXPLAIN / PROFILE Plan`, 151 girdili (`72` anahtar sözcük + `11` agregasyon + `57` fonksiyon + `11` prosedür) aranabilir `CYPHER_REFERENCE`, 24 hazır sorgu (9 Graph Analytics & Phase 6/7 + 15 Core/Advanced) ve 28 senaryolu Neo4j Benchmark log-ölçekli karşılaştırma çubukları.
- `crates/graph-studio/tests/studio_api.rs` — Gerçek geçici portlu `tiny_http` + `ureq` uçtan uca API testleri (`params`, `/api/profile`, `/api/compact`, exact/range indeks & unique constraint yaşam döngüsü, `409 Conflict`, `CALL algo.*`/`db.stats`, ACID rollback & vektör benzerliği, 151 girdi parity testi, 0 harici CDN).

## Değişmez Mimari Kurallar
1. **Sıfır Kilit Disiplini:** `StudioServer` istekleri tek iş parçacığında `StudioApp` (`&mut InMemoryGraphStore`) üzerinde sırayla işler. `Arc<Mutex<...>>` veya `Arc<RwLock<...>>` eklemek **YASAKTIR**. Test sunucusunu durdurmak için yalnızca `std::sync::mpsc::channel` + `recv_timeout` kullan.
2. **Sıfır Harici CDN Bağımlılığı:** `static/{index.html,styles.css,app.js}` tamamen tek ikiliye (`include_str!`) gömülü ve %100 offline çalışır; harici font, JS veya CSS URL'si ekleme.
3. **Sıfır `unwrap()` / `expect()` / `unsafe`:** Tüm JSON ayrıştırma, HTTP istek gövdesi okuma ve `QueryEngine` hataları düzgün `400`/`404`/`409`/`500` JSON yanıtlarına dönüştürülür.
4. **Hata ve Çökme İzolasyonu:** Geçersiz Cypher veya eksik `$param` `400 Bad Request`, `GraphError::ConstraintViolation` `409 Conflict` ile `{ "ok": false, "error": "..." }` döner; sunucu asla çökmez.

## REST API Sözleşmesi
- `GET /`, `GET /styles.css`, `GET /app.js` — Gömülü Web UI varlıkları.
- `GET /api/health` — `{ status, version }`.
- `GET /api/overview` — Canlı düğüm/kenar sayıları, etiketler, ilişki tipleri, `indexes` (exact), `range_indexes`, `constraints` (unique), `wal_path`, `sync_mode`, `wal_bytes` ve ilk 150 düğüm + aralarındaki kenarlar.
- `POST /api/query` — `{ cypher, params? }` -> `{ ok, columns, rows, graph: { nodes, edges }, stats, elapsed_us, table, plan, profile?, schema_changed }`.
- `POST /api/explain` — `{ cypher, params? }` -> `{ ok, plan }`.
- `POST /api/profile` — `{ cypher, params? }` -> `{ ok, columns, rows, graph: { nodes, edges }, stats, elapsed_us, table, profile, schema_changed }`.
- `POST /api/indexes` / `DELETE /api/indexes` — `{ label, property, kind?: "exact" | "range" }` (varsayılan `"exact"`; kalıcı WAL tag `16`/`17` veya `19`/`20`).
- `POST /api/constraints` / `DELETE /api/constraints` — `{ label, property }` (kalıcı WAL tag `21`/`22`; tekrar ihlalinde `409 Conflict`).
- `POST /api/compact` — `GraphStore::compact_wal()` çalıştırır ve `{ ok, stats: CompactionStats }` döner.
- `POST /api/seed` / `POST /api/clear` / `POST /api/flush` — Demo graf yükleme, temizleme ve WAL flush.
- `GET /api/benchmarks` — `baseline.json` (28 senaryo, `Graph Algorithms` dahil) + kardeş `BENCHMARK_LOG.md` içindeki son canlı Neo4j kıyaslaması.

## Doğrulama Adımları
1. `node --check crates/graph-studio/static/app.js` — JS sözdizimi kontrolü.
2. `cargo test -p graph-studio` ve `cargo clippy -p graph-studio --all-targets -- -D warnings`.
3. Canlı görsel kontrol: `cargo run --release -p graph-studio -- --port 7475 --seed-demo` başlatıp tarayıcıda PageRank boyutlandırma, Communities renklendirme, Dijkstra yol vurgusu, `EXACT`/`RANGE`/`UNIQUE` şema yöneticisi, `PROFILE`, `$params`, 151 girdili `? Ref` ve 28 senaryolu Benchmark sekmesini sıfır konsol hatasıyla doğrula.

## Öğrenilen Kurallar ve Tuzaklar
1. **Dinamik Düğüm Yarıçapı Tutarlılığı (`static/app.js`):** PageRank (`15px..34px`) ve Triangle Heat (`18px..30px`) analitik katmanları aktifken `GraphViewport::_nodeRadius(node)` tüm çizim ve etkileşim noktalarında (`_edgeGeometry` self-loop, `_hitTest`, ok ucu durma mesafesi `dstR + 4`, halo halkaları, altyazı konumu) tutarlı kullanılmalıdır.
2. **`CALL db.stats()` Anahtar Sözcük Sütunları (`static/app.js`):** `labels`, `indexes` ve `constraints` `graph-cypher` lexer'ında anahtar sözcük olduğu için hazır sorguda bağımsız `CALL db.stats() YIELD *` kullan (veya `RETURN` içinde backtick ile kaçır).
3. **Sıkı Opsiyonel JSON `params` & `409 Conflict` Haritalaması (`src/api.rs`):** `deserialize_with` ile eksik `params` ile açık `"params": null` ayrılır; `graph_error_to_response`, `GraphError::ConstraintViolation` hatalarını `409 Conflict` olarak döner.
4. **Hazır Sorgu Çift Tıklama Koruması & `EXPLAIN` Sekme Yönlendirmesi (`static/app.js`):** `bindUi()` idempotent `state.uiBound` ile korunur, `queryInFlight` boyunca `.preset-btn` devre dışı bırakılır + `300ms` dedup uygulanır; `EXPLAIN` ile biten çoklu betikler (`columns: ["plan"]`) doğrudan `EXPLAIN / PROFILE Plan` sekmesine yönlendirilir ve `schema_changed` geldiğinde `/api/overview` tazelenir.
5. **151 Girdili Referans Paritesi, Düzgün Birleştirme & PNG/CSV (`static/app.js`, `tests/studio_api.rs`):** `CYPHER_REFERENCE` tam `72` anahtar sözcük + `11` agregasyon + `57` fonksiyon + `11` prosedür (`151` girdi) taşır (testle doğrulanır). Global `[hidden] { display: none !important; }`, `GraphViewport::mergeGraph` radyal birleştirme, `--bg-canvas` composited PNG ve RFC-4180 CSV dışa aktarma korunur.
