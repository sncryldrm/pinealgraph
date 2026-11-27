---
name: graph-studio-ui
description: Gömülü sıfır kilitli Graph Studio HTTP sunucusu, REST API ve offline interaktif Web UI geliştirme ve doğrulama kuralları.
---

# Skill: Graph Studio Gömülü Web UI (`graph-studio-ui`)

Bu skill, `crates/graph-studio` içindeki gömülü HTTP sunucusuna, REST JSON API uç noktalarına veya offline interaktif Web UI'a yeni özellik eklerken uyulması gereken mimari kuralları ve doğrulama adımlarını tanımlar.

## Ne Zaman Kullanılır?
- Graph Studio Web UI'ına yeni görselleştirme, sekme, hazır Cypher sorgusu veya görsel düzenleme özelliği eklerken.
- `/api/*` REST uç noktalarını genişletirken veya yanıt şemasını değiştirirken.
- `graph-studio` CLI bayraklarını veya demo veri setini güncellerken.

## Gerçek Dosya Haritası ve Semboller
- `crates/graph-studio/Cargo.toml` — Bağımlılıklar (`tiny_http`, `clap`, `serde`, `serde_json`, `graph-*`; testlerde `ureq`, `tempfile`).
- `crates/graph-studio/src/lib.rs` — Kök dışa aktarımlar (`CliArgs`, `FsyncArg`, `StudioApp`, `StudioServer`, `RunningStudioServer`, `seed_demo_graph`).
- `crates/graph-studio/src/main.rs` — `CliArgs::parse()` ikili giriş noktası ve başlangıç bilgisi.
- `crates/graph-studio/src/cli.rs` — `--host` (`127.0.0.1`), `--port` (`7475`), `--db <PATH>`, `--fsync <on|off>`, `--seed-demo`, `--baseline-path` (`benchmarks/baseline.json`).
- `crates/graph-studio/src/server.rs` — Sıfır kilitli `StudioServer` (tek döngüde `tiny_http::Server` + `&mut StudioApp`) ve `mpsc::channel` ile temiz kapanan `RunningStudioServer`.
- `crates/graph-studio/src/api.rs` — `StudioApp` (`handle_request`, `parse_query_params`, `json_to_property_value`), gömülü statik varlıklar (`include_str!`), çoklu Cypher ayırıcı, özyinelemeli alt graf (`EvalValue::{Node,Edge,Path,Map,List}`) + indüklenen kenar çıkarıcı, `POST /api/{query,explain,profile,compact,indexes,seed,clear,flush}` ve `GET /api/{health,overview,benchmarks}` rotaları.
- `crates/graph-studio/src/demo.rs` — `seed_demo_graph` (32 düğüm, 54 kenar; `:Person`, `:Company`, `:Technology`, `:City`, `:Movie`).
- `crates/graph-studio/static/index.html` — Semantik SPA yerleşimi (üst çubuk, `Compact WAL`, `? Ref` modalı, `+ Node`/`+ Edge` modalı, `$ Params` çekmecesi, sol kenar çubuğu, Cypher editörü, 5 sonuç sekmesi).
- `crates/graph-studio/static/styles.css` — Koyu (varsayılan) ve açık tema değişkenleri, global `[hidden] { display: none !important; }`, dar genişlik yanıt veren düzen.
- `crates/graph-studio/static/app.js` — `GraphViewport` (`mergeGraph` dahil HiDPI force-directed Canvas, çift tıklamayla 1-hop genişletme, yarı saydam kenar etiketi hapları, `scale < 0.52` otomatik gizleme, PNG dışa aktarma), Inspector içi özellik/etiket düzenleme & silme, sıralanabilir Tablo + RFC-4180 CSV dışa aktarma, `[rows=N, elapsed_us=T]` vurgulu `EXPLAIN / PROFILE Plan`, 124 girdili (`62` anahtar sözcük + `11` agregasyon + `51` fonksiyon) aranabilir `CYPHER_REFERENCE`, 15 hazır sorgu ve 24 senaryolu Neo4j Benchmark log-ölçekli karşılaştırma çubukları.
- `crates/graph-studio/tests/studio_api.rs` — Gerçek geçici portlu `tiny_http` + `ureq` uçtan uca API testleri (`params`, `/api/profile`, `/api/compact`, indeks geçişi, 0 harici CDN).

## Değişmez Mimari Kurallar
1. **Sıfır Kilit Disiplini:** `StudioServer` istekleri tek iş parçacığında `StudioApp` (`&mut InMemoryGraphStore`) üzerinde sırayla işler. `Arc<Mutex<...>>` veya `Arc<RwLock<...>>` eklemek **YASAKTIR**. Test sunucusunu durdurmak için yalnızca `std::sync::mpsc::channel` + `recv_timeout` kullan.
2. **Sıfır Harici CDN Bağımlılığı:** `static/{index.html,styles.css,app.js}` tamamen tek ikiliye (`include_str!`) gömülü ve %100 offline çalışır; harici font, JS veya CSS URL'si ekleme (entegrasyon testi bunu doğrular).
3. **Sıfır `unwrap()` / `expect()` / `unsafe`:** Tüm JSON ayrıştırma, HTTP istek gövdesi okuma ve `QueryEngine` hataları düzgün `400`/`404`/`500` JSON yanıtlarına dönüştürülür.
4. **Hata ve Çökme İzolasyonu:** Geçersiz Cypher, eksik `$param` veya nesne olmayan `params` sunucuyu asla düşürmez; `{ "ok": false, "error": "..." }` ile `400 Bad Request` döner.

## REST API Sözleşmesi
- `GET /`, `GET /styles.css`, `GET /app.js` — Gömülü Web UI varlıkları.
- `GET /api/health` — `{ status, version }`.
- `GET /api/overview` — Canlı düğüm/kenar sayıları, etiketler, ilişki tipleri, ikincil indeksler, `wal_path`, `sync_mode`, `wal_bytes` ve ilk 150 düğüm + aralarındaki kenarlar.
- `POST /api/query` — `{ cypher, params? }` -> `{ ok, columns, rows, graph: { nodes, edges }, stats, elapsed_us, table, plan, profile? }`.
- `POST /api/explain` — `{ cypher, params? }` -> `{ ok, plan }`.
- `POST /api/profile` — `{ cypher, params? }` -> `{ ok, columns, rows, graph: { nodes, edges }, stats, elapsed_us, table, profile }`.
- `POST /api/indexes` / `DELETE /api/indexes` — `{ label, property }` ikincil indeks yönetimi (kalıcı WAL tag `16`/`17`).
- `POST /api/compact` — `GraphStore::compact_wal()` çalıştırır ve `{ ok, stats: CompactionStats }` döner.
- `POST /api/seed` / `POST /api/clear` / `POST /api/flush` — Demo graf yükleme, temizleme ve WAL flush.
- `GET /api/benchmarks` — `baseline.json` (24 senaryo) + kardeş `BENCHMARK_LOG.md` içindeki son canlı Neo4j kıyaslaması.

## Doğrulama Adımları
1. `node --check crates/graph-studio/static/app.js` — JS sözdizimi kontrolü.
2. `cargo test -p graph-studio` ve `cargo clippy -p graph-studio --all-targets -- -D warnings`.
3. Canlı görsel kontrol: `cargo run --release -p graph-studio -- --port 7475 --seed-demo` başlatıp tarayıcıda graf tuvali, çift tıklamayla genişletme, `PROFILE`, `$params`, `+ Node`, `? Ref`, tema geçişi ve 24 senaryolu Benchmark sekmesini sıfır konsol hatasıyla doğrula.

## Öğrenilen Kurallar ve Tuzaklar
1. **Paralel Kenarlar ve Self-Loop Çizimi (`static/app.js`):** İki düğüm arasındaki ters yönlü veya çoklu kenarların üst üste binmemesi için grup indeksine göre karesel Bézier (`quadraticCurveTo`) yay ofseti, self-loop için tepe dairesel döngüsü, okunurluk için tema uyumlu yarı saydam etiket hapı ve `scale < 0.52` gizleme eşiği uygulanır.
2. **İndüklenen Kenar Çıkarımı (`src/api.rs`):** Yalnızca düğüm döndüren sorgularda (ör. `MATCH (n:Person) RETURN n`) graf görünümünün bağlantısız noktalara dönüşmemesi için sonuçtaki düğümler arasındaki kenarlar `GraphStore::for_each_neighbor` ile otomatik eklenir.
3. **Sıkı Opsiyonel JSON `params` Doğrulaması (`src/api.rs`):** Varsayılan `#[serde(default)] params: Option<Value>` açıkça gönderilen `"params": null` alanını eksik alanla karıştırır; `deserialize_with` sarmalayıcısı (`Value::deserialize(d).map(Some)`) kullanarak eksik alanı boş `QueryParams`, nesne olmayan tüm açık değerleri (`null`, dizi, sayı, iç içe nesne) `400 Bad Request` olarak ayır.
4. **Düzgün Graf Birleştirme ve Görsel Düzenleme (`static/app.js`):** Tüm görsel mutasyonları (`+ Node`, `+ Edge`, Inspector `SET`/`REMOVE`/`DELETE`, çift tıklamayla 1-hop genişletme) backtick-korumalı tanımlayıcılar ve `$param` ile yürüt; `GraphViewport::mergeGraph` yeni düğümleri çapası etrafında radyal yerleştirip `fitView()` çağırmadan ekler ki mevcut düzen bozulmasın.
5. **HTML `[hidden]` Önceliği, İstek Tekilleştirme ve PNG/CSV Dışa Aktarma (`static/styles.css`, `static/app.js`):** Global `[hidden] { display: none !important; }` kuralını koru; `state.queryInFlight` ile çift/iptal edilen `fetch` çağrılarını engelle; PNG dışa aktarımında şeffaf arka plan yerine `--bg-canvas` rengini offscreen tuvale boyayıp `toDataURL('image/png')` al; CSV için RFC-4180 kaçış uygula.
