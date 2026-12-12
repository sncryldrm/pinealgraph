# PLAN.md — Rust Embedded Property Graph DB

Bu dosya projenin çalışma fazlarını, bağımlılık bariyerlerini, ajan sorumluluklarını ve tamamlanma kriterlerini takip eder.

## Genel Mimari Hedef
Sıfırdan Rust ile yazılmış, gömülü (embedded) çalışabilen, Cypher alt kümesini (`CREATE`, `MATCH`, `WHERE`, `RETURN`, `SET`, `DELETE`, `DETACH DELETE`, `*min..max` değişken uzunluklu yollar) destekleyen, WAL tabanlı kalıcılığa sahip, kendi kendini geliştiren skill altyapılı ve Neo4j ile sürekli karşılaştırmalı benchmark sistemli Property Graph veritabanı.

---

## Faz 0: Temel Kurulum, Anayasa ve Çekirdek Sözleşme (Bariyer)
Paralel worker başlatılmadan önce koordinatör tarafından tamamlanır:
- [x] Workspace iskeleti (`Cargo.toml`, `.gitignore`, 6 crate dizini)
- [x] Proje anayasası (`AGENTS.md`) ve mimari tasarım belgesi (`docs/ARCHITECTURE.md`)
- [x] İlk skill seti iskeletleri:
  - `.agent/skills/add-cypher-feature/SKILL.md`
  - `.agent/skills/storage-and-indexing/SKILL.md`
  - `.agent/skills/benchmark-vs-neo4j/SKILL.md`
- [x] `crates/graph-core` veri modeli (`NodeId`, `EdgeId`, `Direction`, `PropertyValue`, `Node`, `Edge`, `AdjEntry`), `GraphError` (`thiserror`), `GraphStore` trait imzalarının kilitlenmesi ve birim testleri
- [x] `cargo check --workspace` ve `cargo test -p graph-core` geçişi + ilk git commit

## Faz 1: Paralel Çekirdek Alt Sistemler
Faz 0 bariyeri geçildikten sonra paralel olarak yürütülür:
- [x] **@storage (`crates/graph-storage`)**:
  - Arena/slot tabanlı in-memory property graph deposu (pointer/`Rc`/`RefCell` döngüsü yok, yalnızca yoğun `u64` ID'ler)
  - Yönlü (`Outgoing`, `Incoming`) ve yönsüz (`Both`) komşuluk indeksleri + label indeksi + opsiyonel `(label, property)` ikincil indeksi
  - CRC32 korumalı ikili WAL formatı, `SyncMode::Fsync` (`fsync=on`) ve `SyncMode::Buffered` (`fsync=off`) konfigürasyonları, açılışta deterministik crash recovery (kısmi kuyruk kaydı toleransı dahil)
  - Kapsamlı birim ve kalıcılık/recovery testleri
- [x] **@cypher (`crates/graph-cypher`)**:
  - Konum (line/column) takip eden Lexer
  - Recursive-descent Parser ve eksiksiz AST (`CREATE`, `MATCH`, `WHERE`, `RETURN`, `SET`, `DELETE`, `DETACH DELETE`, `ORDER BY`, `SKIP`, `LIMIT`, `DISTINCT`, `COUNT`, `*min..max` değişken uzunluklu ilişkiler, boolean/karşılaştırma/string/liste/aritmetik ifadeler)
  - Kapsamlı geçerli ve hatalı sorgu parser testleri
- [x] **@engine (`crates/graph-engine`)**:
  - AST -> Logical Plan -> Physical Plan dönüştürücü (label cardinality tabanlı başlangıç düğümü seçimi, filtre pushdown, değişken uzunluklu yol genişletme planı)
  - `GraphStore` üzerinden doğrudan çalışan (`&mut S`, `Arc<RwLock>` olmadan) pattern matching executor, `QueryResult` tablo çıktısı ve mutasyon (`CREATE`/`SET`/`DELETE`/`DETACH DELETE`) desteği
  - Mock ve gerçek store üzerinde kapsamlı sorgu testleri
- [x] **@bench (`crates/graph-bench`, `bench/neo4j/`, `benchmarks/`)**:
  - `bench/neo4j/docker-compose.yml` (sabit heap ve pagecache limitli tekrarlanabilir Neo4j 5 Community Edition konteyneri)
  - `criterion` mikro/makro benchmark paketi (tekil & 10k/100k batch node/edge yazma, `SET`/`DELETE`, 1/2/3-hop & filtreli `MATCH ... WHERE ... RETURN`, WAL `fsync=on` vs `fsync=off`)
  - `bench-runner` (`cargo run --release -p graph-bench -- --compare-neo4j`): ops/sec, p50/p95/p99, donanım özeti, önceki baseline'a göre `% delta` hesaplama, %5 regresyon kapısı uyarısı/kontrolü, Docker yoksa yerel baseline alıp Neo4j adımını uyarı + tek satır komutla atlama
  - `benchmarks/BENCHMARK_LOG.md` ve makine okunur baseline JSON şablonu

## Faz 2: Entegrasyon, Gerçek Benchmark & Kendini Güncelleme
Faz 1 dalları birleştirilip `cargo test --workspace` geçtikten sonra yürütülür:
- [x] **@cli (`crates/graph-cli`)**:
  - İnteraktif Cypher REPL (`--db <path>`, `--fsync on|off`, `--exec <query>`, `:help`, `:stats`, `:quit` meta komutları, tablo formatlı çıktı)
  - Diskten WAL ile geri yükleme (restart recovery) dahil uçtan uca Cypher entegrasyon testleri
- [x] **@bench (Baseline & Neo4j Koşusu)**:
  - Gerçekleşen tam motor üzerinden ilk `criterion` ve `bench-runner` baseline koşusunu al
  - Docker erişilebilirse Neo4j konteynerini başlatıp gerçek karşılaştırma tablosunu, erişilemiyorsa yerel baseline + Neo4j atlama notu ve tek satırlık çalıştırma komutunu `benchmarks/BENCHMARK_LOG.md` içine işle
- [x] **Skill Güncelleme (Kendini Geliştirme Döngüsü)**:
  - `.agent/skills/add-cypher-feature/SKILL.md`, `.agent/skills/storage-and-indexing/SKILL.md`, `.agent/skills/benchmark-vs-neo4j/SKILL.md` dosyalarını gerçek dosya yolları, semboller ve implementasyon sırasında öğrenilen kurallarla güncelle
- [x] **@verifier (Bağımsız Denetim)**:
  - Tüm crate'lerde `unwrap()`/`expect()` taraması, `Rc`/`RefCell`/`Arc<RwLock>`/unsafe taraması, gevşetilmiş assertion denetimi
  - `.agent/skills/*.md` doğruluk/güncellik kontrolü
  - Benchmark baseline & `%5` regresyon kapısı uyumluluk kontrolü
  - `cargo test --workspace` ve `cargo clippy --workspace --all-targets -- -D warnings` sıfır hata / sıfır uyarı doğrulaması

---

## Bitiş Şartı
- [x] `cargo test --workspace` -> 0 hata (86 passed, 0 failed, 0 ignored)
- [x] `cargo clippy --workspace --all-targets -- -D warnings` -> 0 hata, 0 uyarı
- [x] İlk benchmark baseline alınmış ve `benchmarks/BENCHMARK_LOG.md` doldurulmuş
- [x] `.agent/skills/` dosyaları gerçek kod yolları ve öğrenilen kurallarla güncellenmiş
- [x] `PLAN.md` üzerindeki tüm maddeler `[x]` olarak işaretlenmiş

---

## Faz 3: Performans İyileştirmeleri, Kapsamlı Cypher Genişletmesi & Graph Studio Web UI
- [x] **Wave 0 (Koordinatör Bariyeri)**:
  - `GraphStore` trait'ine indeks/meta veri kancaları (`create_property_index`, `drop_property_index`, `list_labels`, `list_rel_types`, `list_property_indexes`) ve `graph-storage` implementasyonu
  - `crates/graph-studio` crate iskeleti + workspace bağımlılıkları (`regex`, `tiny_http`) ve `Cargo.lock` kilitleme
- [x] **@cypher-ext (`crates/graph-cypher`) — Tam Cypher Anahtar Sözcük Genişletmesi**:
  - Yeni yan tümceler: `OPTIONAL MATCH`, `WITH` (`DISTINCT`, `ORDER BY`, `SKIP`, `LIMIT`, `WHERE`), `UNWIND ... AS ...`, `MERGE` (`ON CREATE SET` / `ON MATCH SET`), `REMOVE` (`n.prop`, `n:Label`), `UNION` / `UNION ALL`, `EXPLAIN`, `CREATE INDEX` / `DROP INDEX`, `SET +=` / `SET =`
  - Yeni ifadeler: `CASE [expr] WHEN ... THEN ... [ELSE ...] END`, `=~` regex, map literalleri `{k: v}`, liste indeksleme `l[i]` & dilimleme `l[a..b]`, liste comprehension `[x IN l WHERE ... | ...]`, `ALL`/`ANY`/`NONE`/`SINGLE`, `EXISTS(...)`, `shortestPath(...)`, `COUNT(DISTINCT)`/`COLLECT(DISTINCT)`/`SUM`/`AVG`/`MIN`/`MAX`
  - Her anahtar sözcük ve kenar durum için kapsamlı lexer/parser testleri
- [x] **@perf-engine (`crates/graph-engine`) — Performans Optimizasyonları & Tam Yürütücü**:
  - `LIMIT` erken-durdurma (`early-stop`) pushdown optimizasyonu (`Expand`, `VarLengthExpand`, `Filter` + taramalar) ve sıcak döngü tahsis iyileştirmeleri
  - Tüm yeni Cypher yan tümceleri, ifadeleri, agregasyonları (`SUM`/`AVG`/`MIN`/`MAX`/`COLLECT`/`COUNT(DISTINCT)`) ve skaler/metin/matematik/liste/yol fonksiyonlarının tam implementasyonu
  - Kapsamlı birim + entegrasyon test paketi (tüm anahtar sözcükler + `LIMIT` pushdown doğrulaması)
- [x] **@studio (`crates/graph-studio`) — Graph Studio Web UI**:
  - Sıfır kilitli gömülü HTTP sunucu (`tiny_http`, tek-sahipli `&mut InMemoryGraphStore`), REST JSON API (`/api/query`, `/api/explain`, `/api/overview`, `/api/indexes`, `/api/seed`, `/api/flush`, `/api/benchmarks`)
  - Tek ikili içine gömülü interaktif Web UI: force-directed graf tuvali, Cypher editörü & hazır sorgu galerisi, Tablo / `EXPLAIN` / JSON / Canlı Neo4j Benchmark sekmeleri, etiket/ilişki/indeks yan paneli, koyu/açık tema
  - Kapsamlı HTTP API entegrasyon testleri

## Faz 4: Canlı Neo4j Kıyaslaması, Görsel UI Doğrulama, Skill Güncelleme & Denetim
- [x] **@bench-opt (`crates/graph-bench`, `benchmarks/`)**:
  - Yeni Cypher senaryoları (`OPTIONAL MATCH`, `WITH`+aggregation, `UNWIND`, `MERGE`, `shortestPath`, `LIMIT` pushdown) ekleme
  - Canlı Neo4j 5 CE üzerinde optimizasyon sonrası tam karşılaştırmalı koşu, `% delta` & `%5` regresyon kapısı doğrulaması, `benchmarks/BENCHMARK_LOG.md` güncellemesi
- [x] **Görsel Tarayıcı Doğrulaması**:
  - `graph-studio` sunucusunu demo veriyle başlatıp gerçek tarayıcıda graf çizimi, Cypher sorguları, `EXPLAIN`, indeks oluşturma, tema geçişi ve Benchmark grafiği doğrulaması + ekran görüntüleri
- [x] **Skill & Dokümantasyon Güncellemesi**:
  - `.agent/skills/graph-studio-ui/SKILL.md` (yeni skill) + mevcut skill'ler + `docs/ARCHITECTURE.md` güncellemesi
- [x] **@verifier (Bağımsız Son Denetim)**:
  - `cargo test --workspace` ve `cargo clippy --workspace --all-targets -- -D warnings` sıfır hata/uyarı (112 passed, 0 failed, 0 ignored)
  - Sıfır yasaklı desen (`unwrap`/`expect`/`unsafe`/`Rc`/`RefCell`/`Arc<RwLock>`/`Arc<Mutex>`) ve tüm yeni özellik/skill/benchmark kapısı onayı

---

## Faz 5: Streaming Agregasyon, WAL Compaction, İleri Cypher & Graph Studio UI v2
- [x] **Wave 5.0 (Koordinatör Bariyeri)**:
  - `graph-core` içine `CompactionStats` ve `GraphStore::compact_wal()` sözleşmesinin eklenmesi
- [x] **@storage-v2 (`crates/graph-storage`) — Kalıcı İndeksler & Atomik WAL Compaction**:
  - WAL tag `16 = CreatePropertyIndex`, `17 = DropPropertyIndex`, `18 = AdvanceNextIds` ile ikincil indekslerin restart sonrası otomatik korunması
  - Crash-safe atomik `compact_wal()` (geçici WAL + `sync_data` + atomik `rename` + tombstoned ID koruması) ve kapsamlı kurtarma testleri
- [x] **@cypher-v2 (`crates/graph-cypher`) — Parametreler, `PROFILE`, `FOREACH`, `CALL`, `SHOW`, Map Projection, `REDUCE`**:
  - `$param`, `PROFILE`, `FOREACH`, `CALL { ... }`, `SHOW INDEXES`/`LABELS`/`RELATIONSHIP TYPES`, `allShortestPaths(...)`, Map Projection (`p { .a, b: expr }`), `REDUCE(acc = init, x IN xs | expr)`, üs operatörü `^`
  - Kapsamlı lexer & parser testleri
- [x] **@engine-v2 (`crates/graph-engine`) — Streaming Agregasyon, `UNWIND` Limit Pushdown & İleri Yürütücü**:
  - Sıfır-satır-klonlu streaming push `Aggregate` (`WITH + Aggregation` 5x–10x hızlanma hedefi), `Unwind` `early_limit` pushdown (`~3x` hızlanma hedefi) ve derlenmiş regex önbelleği
  - `execute_with_params`, gerçek satır/süre ölçen `PROFILE`, `FOREACH`, `CALL { ... }`, `SHOW *`, `allShortestPaths`, Map Projection, `REDUCE`, `^` ve ek matematik/istatistik fonksiyonları (`stDev`, `percentileDisc`, `percentileCont`, `to*OrNull`, `isEmpty`, `e`/`pi`/`log`/`log10`/`exp`/`sin`/`cos`/`tan`)
- [x] **@studio-v2 (`crates/graph-studio`) & CLI (`crates/graph-cli`)**:
  - `POST /api/profile`, `POST /api/compact`, `$params` JSON çekmecesi, çift tıklamayla komşu genişletme, Inspector içinden görsel düğüm/kenar ekleme-düzenleme-silme, PNG/CSV/JSON dışa aktarma, aranabilir Cypher Referans modalı, iyileştirilmiş eğri kenar etiketi okunurluğu, yeni hazır sorgular
  - `graph-cli` `:compact` meta komutu ve kalıcı indeks + compaction e2e testleri
- [x] **@bench-v2 (`crates/graph-bench`, `benchmarks/`) — Canlı Neo4j 5 CE Optimizasyon Doğrulaması**:
  - Yeni senaryolar (`WAL Compaction`, `allShortestPaths`, `REDUCE`, `Map Projection`) + canlı `Neo4j 5.26.33` kıyaslamasında `WITH + Aggregation` ve `UNWIND + CASE` hızlanmalarının ölçülmesi
- [x] **Görsel Tarayıcı Doğrulaması, Skill Güncelleme & `@verifier-v2` Son Denetimi**:
  - Canlı tarayıcıda Studio UI v2 doğrulaması (6/6 PASS, 0 konsol hatası) + sunucunun `http://127.0.0.1:7475` üzerinde hazır bırakılması
  - 4 `.agent/skills/*/SKILL.md` dosyası, `docs/ARCHITECTURE.md` ve `PLAN.md` güncellemesi + bağımsız `@verifier-v2` onayı (147 passed, 0 failed, 0 clippy warnings)

---

## Faz 6: Aralık İndeksleri, Tekillik Kısıtları, Dahili Graf Algoritmaları (`CALL algo.*`), `PreparedQuery` & Graph Studio UI v3
- [x] **Wave 6.0 (Koordinatör Bariyeri)**:
  - `graph-core` içine `GraphError::ConstraintViolation` + `GraphStore` aralık indeksi (`*range_index*`, `for_each_node_by_property_range`) ve tekillik kısıtı (`*unique_constraint*`) kancalarının eklenmesi
- [x] **@storage-v3 (`crates/graph-storage`) — BTree Range Index, Uniqueness Constraints & WAL Tag 19–22**:
  - `BTreeMap<OrderedIndexKey, NodeIdSet>` tabanlı $O(\log N + K)$ aralık indeksi (sayısal `Int`/`Float` + string önek aralıkları)
  - Tüm yazma yollarında O(1) `UniqueConstraint` doğrulaması (batch atomikliği dahil)
  - WAL tag `19 = CreateRangeIndex`, `20 = DropRangeIndex`, `21 = CreateUniqueConstraint`, `22 = DropUniqueConstraint` + `compact_wal()` koruması ve kapsamlı testler
- [x] **@cypher-v3 (`crates/graph-cypher`) — `CALL ... YIELD`, `RANGE INDEX`, `CONSTRAINT`, Subquery İfadeleri**:
  - Yeni anahtar sözcükler (`YIELD`, `RANGE`, `CONSTRAINT`, `CONSTRAINTS`, `REQUIRE`, `UNIQUE` => 68 anahtar sözcük)
  - `CALL <proc>(...) [YIELD ... [WHERE ...]]`, `CREATE/DROP [RANGE] INDEX`, `CREATE/DROP CONSTRAINT ... IS UNIQUE`, `SHOW CONSTRAINTS`, `EXISTS { ... }`, `COUNT { ... }`, `COLLECT { ... }`
- [x] **@engine-v3 (`crates/graph-engine`) — `PropertyRangeSeek`, `PreparedQuery` & `CALL algo.*` / `db.*`**:
  - `PropertyRangeSeek` planlayıcı optimizasyonu (aralık `>`/`>=`/`<`/`<=` + `STARTS WITH` önek seek + `LIMIT` pushdown)
  - Lex/parse tekrarını sıfırlayan `PreparedQuery` (`prepare` / `execute_prepared`) API'si
  - 5 dahili graf algoritması (`algo.pageRank`, `algo.connectedComponents`, `algo.dijkstra`, `algo.triangleCount`, `algo.degree`) + 5 `db.*` prosedürü (`stats`, `labels`, `relationshipTypes`, `indexes`, `constraints`) + `EXISTS`/`COUNT`/`COLLECT` alt sorgu ifadeleri + ek fonksiyonlar (`toStringOrNull`, `randomUUID`, `date`)
- [x] **@studio-v3 (`crates/graph-studio`) & `@cli-v3` (`crates/graph-cli`)**:
  - Studio UI v3: PageRank dinamik düğüm boyutlandırma, Connected Components topluluk renklendirmesi, Dijkstra yol vurgusu, 1-tık Analytics paneli, Range Index & Unique Constraint yöneticisi (`/api/constraints`), 28 senaryolu Benchmark sekmesi, Faz 5 UI cilalarının giderilmesi
  - CLI v3: `:stats` aralık indeksi/kısıt gösterimi, `:help` güncellemesi, kalıcı range index + unique constraint + `CALL algo.*` e2e testleri
- [x] **@bench-v3 (`crates/graph-bench`, `benchmarks/`) — 28 Senaryolu Canlı Neo4j 5.26.33 Kıyaslaması**:
  - Yeni senaryolar: `query_range_index_seek` (canlı Neo4j Range Index karşısında), `query_prepared_1hop`, `algo_pagerank_10k`, `algo_connected_components_10k` + Criterion (`6` grup / `25` benchmark)
- [x] **Canlı Tarayıcı Doğrulaması, Skill Güncelleme & `@verifier-v3` Son Denetimi**:
  - Studio v3 canlı tarayıcı QA'sı (7/7 PASS, 0 konsol hatası, 23/23 `200 OK`, sunucu `http://127.0.0.1:7475` üzerinde canlı) + 4 skill, `docs/ARCHITECTURE.md` ve `PLAN.md` güncellemesi + bağımsız `@verifier-v3` onayı (178 passed, 0 failed, 0 clippy warnings)

---

## Faz 7: 3 Yönlü Docker-vs-Docker Neo4j Kıyaslaması, ACID Transaction (`BEGIN`/`COMMIT`/`ROLLBACK`) & Vektör k-NN Analitiği
- [x] **@docker-bench (`Dockerfile`, `bench/docker-compose.compare.yml`, `crates/graph-bench`, `benchmarks/`)**:
  - Multi-stage `Dockerfile` + `.dockerignore` ile `rust-graph-db` (`graph-studio` HTTP sunucusu, dayanıklı WAL `fsync=on`, 164 MB imaj, 2.4s sağlıklı) konteyner imajı
  - `bench/docker-compose.compare.yml` ile `rust-graph-db` (`7476:7475`) ve `Neo4j 5.26.33` (`7474:7474`) konteynerlerini aynı Docker ortamında ayağa kaldırma
  - `crates/graph-bench/src/rust_http.rs` + `--compare-docker-http` ile 3 yönlü canlı kıyaslama (`gömülü in-process` vs `rust-graph-db Docker HTTP` vs `Neo4j 5.26.33 Docker HTTP` — Docker HTTP'de 18/20 galibiyet) ve `benchmarks/BENCHMARK_LOG.md` raporu
- [x] **@feat-phase7 (`crates/graph-{core,storage,cypher,engine,cli}`)**:
  - Açık **ACID Transaction (`BEGIN` / `COMMIT` / `ROLLBACK`)**: `GraphStore` transaction API'si, `graph-storage` geri alma günlüğü (`UndoOp`) + ertelenmiş atomik WAL yazımı (`append_records_atomic`), `72` Cypher anahtar sözcüğü, CLI/REPL ve crash-safe rollback testleri
  - **Vektör Benzerliği & k-NN:** `cosineSimilarity`, `euclideanDistance`, `dotProduct` (`57` fonksiyon) ve `CALL algo.knn(label, embeddingProp, queryVector, k [, metric]) YIELD node, score` (`11` prosedür) + kapsamlı testler
- [x] **Skill Güncelleme, Studio Senkronizasyonu & Bağımsız Denetim (`@verifier-v4`)**:
  - `.agent/skills/*`, `docs/ARCHITECTURE.md`, `crates/graph-studio` (151 girdili `? Ref`, 24 hazır sorgu) ve `PLAN.md` güncellemesi + `cargo test --workspace` (192 passed, 0 failed, 0 ignored) ve `cargo clippy --workspace --all-targets -- -D warnings` sıfır hata/uyarı doğrulaması

---

## Faz 8: HTTP/1.1 Keep-Alive Sunucusu, `PropertyIndexJoin`, `compact: true` & 20/20 Canlı Docker-vs-Neo4j Zaferi
- [x] **@engine-p8 (`crates/graph-{core,engine}`)**:
  - Çalışma zamanı `PropertyIndexJoin` (`UNWIND $rows` & ilişkili `OPTIONAL MATCH`), `exec_create` toplu `create_nodes_batch`/`create_edges_batch` fast path'leri ve çoklu-işlem mutasyonları için örtük tek-`sync_data()` WAL transaction sarmalaması (`is_wal_enabled`, `plan_needs_implicit_tx`)
- [x] **@studio-p8 (`crates/graph-studio`)**:
  - `tiny_http` yerine sıfır-kilitli özel HTTP/1.1 Keep-Alive sunucusu (`TcpListener` + `TCP_NODELAY` + 64 KiB tampon + `chunked`/`100-continue`/8 MiB sınırı), `StudioApp::prepared_cache`, tek-geçişli `QueryParams` çözümü ve sıfır-tahsisli `compact: true` yanıt modu
- [x] **@bench-p8 (`crates/graph-bench`, `benchmarks/`)**:
  - `RustHttpClient` `compact: true` + `5,000`-satırlık `UNWIND $rows` düğüm/kenar parça eşitliği ve canlı 3 yönlü Docker-vs-Docker kıyaslamasında **20/20** galibiyet (`Batch Node 10k` `21.51x`, `1-Hop` `19.04x`, `Batch Node 100k` `6.69x`, `Batch Edge 612.2k` `5.17x`)

---

## Faz 9: Sıfır-Tahsisli Depolama/İndeks/WAL, `ParamElem` + Akışlı `CreateOp`, Şema-Sürümlü `plan_template` & `lto = "fat"`
- [x] **@storage-p9 (`crates/graph-{core,storage}`, `Cargo.toml`)**:
  - Small-Set `NodeIdSet { Empty, Single, Many }`, `FastHashMap`, tek-etiketli/tek-tipli toplu yazma fast path'leri, `schema_version: u64`, `WAL_BUF_CAPACITY = 256 KiB` ön-rezerve toplu kodlama ve `[profile.release] lto = "fat"`
- [x] **@engine-studio-p9 (`crates/graph-{engine,studio}`)**:
  - Sıfır-klonlu `UNWIND $param` (`BindingValue::ParamElem` + `try_borrow_index_key`), akışlı üst-düzey `CreateOp`, şema-sürümlü `QueryEngine::plan_template` (`PropertyIndexSeek { value_param }`) + `StudioApp` şablon plan önbelleği, `;`-siz tekil sorgu fast path'i ve Keep-Alive bağlantı başı `mpsc`/tampon yeniden kullanımı
- [x] **Canlı Doğrulama, Skill/Dokümantasyon Güncellemesi & Son Denetim**:
  - Canlı 3 yönlü benchmark (`1 PASS`, `27 IMPROVED`, `0 REGRESSION`; `Batch Node 10k` `35.79M ops/s`, `WAL Batch 10k fsync=off` `10.38M ops/s`, Docker HTTP okumaları `132–170 µs` p50, `WITH + Aggregation` `10.3x` / `OPTIONAL MATCH` `7.5x` öz-hızlanma), 4 `.agent/skills/*/SKILL.md` + `docs/ARCHITECTURE.md` + `PLAN.md` güncellemesi, `cargo test --workspace` (201 passed, 0 failed, 0 ignored) ve `cargo clippy --workspace --all-targets -- -D warnings` (0 uyarı)

---

## Faz 10: Tam Cypher Sözdizimi Uyumluluğu, `$param` Map/`List<Map>` & `:A|B` Label Birleşimleri
- [x] **Zengin Parametre & İfade Desteği (`crates/graph-{cypher,engine,studio}`)**:
  - `QueryParams(BTreeMap<String, EvalValue>)` ile iç içe `Map` / `List<Map>` desteği, `ExecCtx::param_lists` `ParamListRef::{Prop, Eval}` genellemesi, `EvalValueSeed` Studio JSON girişi, noktalı isim-uzaylı fonksiyonlar (`a.b.c(...)`), `acos`/`asin`/`atan`/`atan2`/`radians`/`degrees` + 3 argümanlı yuvarlama modlu `round` ve `:A|B` düğüm label birleşimleri (`MultiLabelScan`, `MultiPropertyIndexSeek`)

## Faz 11: Adlandırılmış İndeks DDL, Transaction Yönetimi & `db.awaitIndexes()`
- [x] **KALICI Adlandırılmış İndeks & Transaction Kontrolü (`crates/graph-{core,storage,cypher,engine}`)**:
  - WAL etiketleri `23..=25` + `compact_wal()` + `UndoOp` destekli `CREATE [RANGE] INDEX <name> IF NOT EXISTS FOR ... ON ...`, `DROP INDEX <name> IF EXISTS`, `SHOW TRANSACTIONS` / `TERMINATE TRANSACTIONS` (`YIELD`/`WHERE` ve açık tx rollback) ile void `CALL db.awaitIndexes()` prosedürü

## Faz 12: Sıfır-Kilitli / Sıfır-Klonlu Eklenti SDK (`crates/graph-engine/src/registry.rs`, `graph-studio`)
- [x] **Genişletilebilir `ProcedureRegistry` & `GraphPlugin` Altyapısı**:
  - `ArgRef<'a>`, `FunctionContext`, `ProcedureContext` (`&mut dyn GraphStore` + iç içe Cypher), `CypherFunction`, `CypherProcedure` (`Read`/`Write`, `Void`, `manages_own_transactions`), `FnFunction`/`FnProcedure`, `AlgoAndDbPlugin`, `QueryEngine` eklenti API'leri ve `StudioApp::with_engine`

## Faz 13: Yerleşik `ApocPlugin` Fonksiyonları & Yazma Prosedürleri (`crates/graph-engine/src/apoc.rs`)
- [x] **11 APOC Fonksiyon ve Yazma Prosedürü**:
  - `apoc.convert.{fromJsonList,toJson}`, `apoc.coll.{toSet,sort}`, `apoc.text.{join,split}`, `apoc.bitwise.op`, `apoc.create.{addLabels,removeLabels,setLabels,relationship}`

## Faz 14: Toplu Transaction Yönetimli `apoc.periodic.iterate`, `apoc.cypher.run` & GraphML Export
- [x] **3 Gelişmiş APOC Prosedürü**:
  - `apoc.periodic.iterate` (`batchSize`, `parallel`, `retries`, `params`, `iterateList`, 13 APOC sütunu, parça başına bağımsız commit/rollback), `apoc.cypher.run` (salt-okunur) ve `apoc.export.graphml.all` (`stream: true` & dosya çıktısı)

## Faz 15: Uçtan Uca E2E Simülasyon, Benchmark (%5 Kapısı), Skill & Dokümantasyon
- [x] **Doğrulama, Performans & Sürekli Öğrenme**:
  - `phase10_plugins_and_apoc` (Ingest -> Base Model -> Island Bridge + özel `GraphPlugin`) ve `StudioApp::with_engine` HTTP testi, `scenarios.rs` Family 7 (**32 senaryo**), `benchmarks/baseline.json` & `benchmarks/BENCHMARK_LOG.md`, yeni `.agent/skills/plugin-and-apoc/SKILL.md` + mevcut skill/doküman güncellemeleri ve sıfır hatalı `cargo test` + `clippy` denetimi

## Faz 16: Neo4j Bolt v4.4 & v5.x İkili Protokolü ve PackStream v1 Uyumluluğu
- [x] **Bolt Protokolü, `dbms.components()` & Docker/CLI Entegrasyonu**:
  - `graph-engine::algo`: Yerleşik `dbms.components()` prosedürü (`"Neo4j Kernel"`, `["5.26.0"]`, `"community"`) ve `StudioApp::{engine, execute_cypher_cached}`
  - `graph-studio::bolt::{mod, packstream}`: PackStream v1 (`Node`, `Edge`, `Path`, temporal yapılar, `List<Map>` parametreleri), Bolt v4.4 & v5.0–5.4 durum makinesi (`HELLO`, `LOGON`/`LOGOFF`, `ROUTE`, `TELEMETRY`, `BEGIN`/`RUN`/`PULL`/`DISCARD`/`COMMIT`/`ROLLBACK`/`RESET`/`GOODBYE`, `NEO4J_AUTH`, `BoltTxDropGuard`)
  - `server.rs` / `cli.rs` / `Dockerfile` / `tests/bolt_protocol.rs`: Tek aktörlü `ServerDispatch::{Http, Bolt}` FIFO tx izolasyonu, `--bolt-port 7687`, `--bolt-auth`, `EXPOSE 7475 7687` ve uçtan uca Bolt TCP testleri
