# ARCHITECTURE.md — Rust Embedded Property Graph DB

## 1. Tasarım İlkeleri

1. **Gömülü (In-Process) ve Sıfır Kilitli Çekirdek:** Depo tek-sahipli Rust borrow kurallarıyla (`&self` okuma, `&mut self` yazma) çalışır. İsteğe bağlı eşzamanlılık üst katman sorumluluğudur; çekirdek kütüphane gereksiz `Arc<RwLock<...>>` maliyeti ödemez.
2. **Yoğun Kimlikli Arena Yerleşimi:** Düğüm ve kenarlar doğrudan `NodeId(u64)` ve `EdgeId(u64)` indeksleriyle adreslenir. Hiçbir düğüm veya kenar başka bir varlığa referans/pointer tutmaz; bu sayede Rust borrow-checker ile çakışma, referans döngüsü ve bellek sızıntısı riski sıfırlanır.
3. **Öngörülebilir Gecikme ve Determinizm:** `PropertyMap` için `BTreeMap<String, PropertyValue>` kullanılarak deterministik serileştirme ve test tekrarlanabilirliği sağlanır; sıcak traversal yolları `for_each_*` geri çağrılarıyla ara vektör tahsisini (`Vec` allocation) en aza indirir.
4. **Sürekli Ölçüm ve Adil Kıyaslama:** Tüm kritik işlemler hem `criterion` mikro-benchmark'ları hem de `bench-runner` ile ölçülür; Neo4j ile kıyaslamada in-process vs. HTTP/Bolt protokol farkı ayrıştırılarak raporlanır.

---

## 2. Veri Modeli (`crates/graph-core`)

- `NodeId(u64)` / `EdgeId(u64)`: Tekdüze artan (`0, 1, 2, ...` veya `1, 2, ...` — başlangıç 0) yoğun kimlikler. Silinen slotlar `Option<Node>` / `Option<Edge>` ile tombstoning yapılır; kimlikler geri dönüştürülmez (stale ID güvenliği).
- `PropertyValue`: `Null | Bool(bool) | Int(i64) | Float(f64) | String(String) | List(Vec<PropertyValue>)`.
  - Cypher üç-değerli mantık (`true` / `false` / `null`) ve sayısal `Int`/`Float` uyumlu karşılaştırma yardımcıları (`eq_cypher`, `partial_cmp_cypher`) `graph-core` içinde merkezileştirilir.
- `Node`: `{ id: NodeId, labels: Vec<String>, properties: PropertyMap }`.
- `Edge`: `{ id: EdgeId, src: NodeId, dst: NodeId, rel_type: String, properties: PropertyMap }`.
- `AdjEntry`: `{ edge_id: EdgeId, neighbor_id: NodeId, direction: Direction }` — tek makine sözcüğü kadar hafif, `Copy` komşuluk kaydı.
- `GraphStore` trait'i:
  - Okuma & Meta Veri: `get_node`, `get_edge`, `all_node_ids`, `all_edge_ids`, `nodes_by_label`, `neighbors`, `node_count`, `edge_count`, `label_count`, `degree`, `schema_version`, `is_wal_enabled`, `has_property_index`, `has_range_index`, `has_named_index`, `has_unique_constraint`, `list_labels`, `list_rel_types`, `list_property_indexes`, `list_range_indexes`, `list_named_indexes`, `list_unique_constraints` ve sıfır-tahsisli `for_each_node_id`, `for_each_node_with_label`, `for_each_neighbor`, `for_each_node_by_property`, `for_each_node_by_property_range` (+ `impl<T: GraphStore + ?Sized> GraphStore for &mut T`).
  - Yazma, İndeks/Kısıt DDL, Transaction & Bakım: `create_node`, `create_nodes_batch`, `create_edge`, `create_edges_batch`, `set_node_property`, `set_node_properties`, `remove_node_property`, `add_node_label`, `remove_node_label`, `set_edge_property`, `set_edge_properties`, `remove_edge_property`, `delete_edge`, `delete_node`, `detach_delete_node`, `create_property_index`, `create_named_property_index`, `drop_property_index`, `create_range_index`, `create_named_range_index`, `drop_range_index`, `drop_index_by_name`, `create_unique_constraint`, `drop_unique_constraint`, `in_transaction`, `begin_transaction`, `commit_transaction`, `rollback_transaction`, `flush`, `compact_wal` (`CompactionStats`).

---

## 3. Depolama, İndeksleme ve WAL (`crates/graph-storage`)

### 3.1 Bellek Yerleşimi
- **Varlık Arenaları:** `nodes: Vec<Option<Node>>` ve `edges: Vec<Option<Edge>>`. `id.as_u64() as usize` ile $O(1)$ doğrudan erişim.
- **Komşuluk İndeksleri:**
  - `outgoing: Vec<Vec<AdjRecord>>` (`NodeId` ile indekslenmiş giden kenarlar).
  - `incoming: Vec<Vec<AdjRecord>>` (`NodeId` ile indekslenmiş gelen kenarlar).
  - `rel_type_ids` ve tüm dahili indeks tabloları deterministik ama düşük maliyetli `FastHashMap` (`FastHasher`) kullanır; tek-etiketli/tek-tipli toplu yazmalarda `create_nodes_batch` ve `create_edges_batch` tekrarlı etiket/tip aramalarını atlayan hızlı yoldan geçer.
  - Yönsüz (`Direction::Both`) sorgular giden ve gelen listeleri birleştirerek (self-loop tekilleştirmesiyle) $O(\deg(v))$ sürede yanıtlar.
- **Label İndeksi:** `LabelIndex` (`FastHashMap<String, NodeIdSet>`) ve toplu `insert_nodes_batch` ile `MATCH (n:Person)` sorguları tüm grafı taramak yerine yalnızca ilgili label'daki düğümleri tarar; `schema_version: u64` sayacı yalnızca gerçek DDL şema değişikliklerinde artarak üst katman şablon plan önbelleğini geçersiz kılar.
- **İkincil İndeksler & Kısıtlar:**
  - **Small-Set `NodeIdSet` (`Empty | Single(NodeId) | Many { ids, positions }`):** Tekil değer kovalarında (özellikle `uid` eşitlik/tekillik indekslerinde) düğüm başına `Vec` + `HashMap` tahsisini sıfırlar.
  - **Eşitlik İndeksi (`PropertyIndex`):** `(label, property_key)` -> `FastHashMap<IndexKey, NodeIdSet>` (toplu `index_nodes_batch` destekli) O(1) lookup (`for_each_node_by_property`).
  - **Sıralı Aralık İndeksi (`RangeIndex`):** Etki alanlarına ayrılmış `BTreeMap`ler (`DomainRangeMap { bools, numbers, strings }`) ile $O(\log N + K)$ aralık (`>`/`>=`/`<`/`<=`) ve sıfır-tahsisli string önek (`STARTS WITH`) araması (`for_each_node_by_property_range`).
  - **Tekillik Kısıtı (`constraint_index`):** Kullanıcı indekslerinden izole edilmiş `PropertyIndex` ile tüm yazma/batch/label yollarında O(1) atomik tekillik denetimi (`GraphError::ConstraintViolation`).

### 3.2 WAL (Write-Ahead Log) Formatı ve Kurtarma
Kalıcılık etkinleştirildiğinde (`StorageConfig::persistent(path, SyncMode)`):
- **Dosya Başlığı:** 8 bayt magic (`b"RGDBWAL\0"`) + `u32` format sürümü (`1`).
- **Kayıt Çerçevesi (Frame):**
  ```text
  [payload_len: u32 LE][crc32: u32 LE][payload: payload_len bytes]
  ```
- **Kayıt Tipleri (25 tag, `1..=25`):**
  - `CreateNode` (`1`), `CreateNodesBatch` (`2`)
  - `CreateEdge` (`3`), `CreateEdgesBatch` (`4`)
  - `SetNodeProperty` (`5`), `SetNodeProperties` (`6`), `RemoveNodeProperty` (`7`), `AddNodeLabel` (`8`), `RemoveNodeLabel` (`9`)
  - `SetEdgeProperty` (`10`), `SetEdgeProperties` (`11`), `RemoveEdgeProperty` (`12`)
  - `DeleteEdge` (`13`), `DeleteNode` (`14`), `DetachDeleteNode` (`15`)
  - `CreatePropertyIndex` (`16`), `DropPropertyIndex` (`17`), `AdvanceNextIds` (`18`)
  - `CreateRangeIndex` (`19`), `DropRangeIndex` (`20`), `CreateUniqueConstraint` (`21`), `DropUniqueConstraint` (`22`)
  - `CreateNamedPropertyIndex` (`23`), `CreateNamedRangeIndex` (`24`), `DropNamedIndex` (`25`)
- **Dayanıklılık Modları (`SyncMode`):**
  - `SyncMode::Fsync` (`fsync=on`): `WAL_BUF_CAPACITY = 256 KiB` tampon ve ön-rezerve toplu kodlama ile her tekil veya batch işlemden sonra `File::sync_data()` çağrılır (elektrik kesintisine dayanıklı).
  - `SyncMode::Buffered` (`fsync=off`): İşletim sistemi sayfa önbelleğine yazılır, `flush()` çağrılana kadar `sync_data` ertelenir (yüksek yazma verimi).
- **Atomik ACID Transaction (`BEGIN` / `COMMIT` / `ROLLBACK`) & Örtük Deyim Transaction'ı:** `InMemoryGraphStore` isteğe bağlı `active_tx: Option<Box<ActiveTransaction>>` ile geri alma günlüğü (`UndoOp`) ve ertelenmiş `pending_wal` tamponu tutar. Transaction dışındaki yazmalar yalnızca tek null-pointer kontrolü öder; çoklu-işlem mutasyon deyimleri (`plan_needs_implicit_tx`, ör. `MERGE ON CREATE SET ...`) motor katmanında otomatik olarak tek `sync_data()`'lı örtük WAL transaction'ına sarılır. Transaction içindeki tüm 21 DML/DDL mutasyonu read-your-own-writes izolasyonu sağlar, `ROLLBACK` anında diske sıfır WAL baytı yazarak LIFO ters sırada geri alınır + arena başlangıç uzunluğuna kesilir, `COMMIT` anında ise `WalWriter::append_records_atomic()` ile tek `sync_data()` çağrısıyla diske kalıcılaştırılır (`compact_wal()` aktif transaction içinde `GraphError::TransactionError` ile reddedilir).
- **Atomik WAL Compaction (`compact_wal`):** Canlı düğüm/kenarları bitişik ID blokları + tombstone boşlukları için `AdvanceNextIds` (monotonik ID garantisi) ve kalıcı şema kayıtlarıyla (`CreatePropertyIndex`, `CreateRangeIndex`, `CreateUniqueConstraint`) aynı dizindeki `<wal_path>.compact.tmp` dosyasına yazar, `sync_data()` sonrası POSIX atomik `rename` ile canlı WAL'ın yerine koyar.
- **Crash Recovery:** Açılışta WAL baştan sona okunur, her kaydın CRC32 sağlaması doğrulanır. Dosya sonundaki yarım kalmış (torn write) kayıt güvenli biçimde kesilip log sonuna kadar tutarlı bellek durumu yeniden kurulur; dosya ortasındaki bozulma ise `GraphError::WalCorruption` döndürür.

---

## 4. Cypher Parser ve AST (`crates/graph-cypher`)

Desteklenen kapsamlı Cypher alt kümesi (**72 case-insensitive anahtar sözcük**):
- **Yazma, Transaction, Upsert ve Döngüsel Mutasyon:** `BEGIN [TRANSACTION]`, `COMMIT [TRANSACTION]`, `ROLLBACK [TRANSACTION]`, `CREATE`, `MERGE <pattern> [ON CREATE SET ...] [ON MATCH SET ...]`, `FOREACH (x IN list | ...)`, `SET n.prop = expr`, `SET n:Label`, `SET n += {k: v}`, `SET n = {k: v}`, `REMOVE n.prop, n:Label`, `DELETE`, `DETACH DELETE`.
- **Okuma, Prosedürler, Alt Sorgular ve Profilleme:** `MATCH`, `OPTIONAL MATCH`, `WITH [DISTINCT] ... [ORDER BY] [SKIP] [LIMIT] [WHERE]`, `UNWIND expr AS var`, `CALL { <subquery> }`, `CALL <proc>(...) [YIELD (* | col [AS alias]) [WHERE ...]]` (void prosedür geçişi dahil), `UNION` / `UNION ALL`, `EXPLAIN <query>`, `PROFILE <query>`, `shortestPath(...)` ve `allShortestPaths(...)`, yönlü/yönsüz/değişken uzunluklu (`*`, `*2`, `*1..3`, `*..3`, `*2..`) ve düğüm/ilişki label birleşimli (`:A|B`) kalıplar.
- **DDL ve Introspection:** `CREATE [RANGE] INDEX [name] [IF NOT EXISTS] FOR (n:Label) ON (n.prop)`, `DROP [RANGE] INDEX ...` & `DROP INDEX name [IF EXISTS]`, `CREATE CONSTRAINT [name] [IF NOT EXISTS] FOR (n:Label) REQUIRE n.prop IS UNIQUE`, `DROP CONSTRAINT ...`, `SHOW INDEXES`, `SHOW LABELS`, `SHOW RELATIONSHIP TYPES`, `SHOW CONSTRAINTS`, `SHOW TRANSACTIONS`, `TERMINATE TRANSACTIONS`.
- **İfadeler, Parametreler ve Operatörler:** Skaler, `Map` ve `List<Map>` `$param` parametreleri, `a.b.c(...)` noktalı isim-uzaylı fonksiyonlar, `AND`, `OR`, `XOR`, `NOT`, `=`, `<>` / `!=`, `<`, `<=`, `>`, `>=`, `=~` (regex), `IS [NOT] NULL`, `CONTAINS`, `STARTS WITH`, `ENDS WITH`, `IN`, aritmetik (`+`, `-`, `*`, `/`, `%`, `^` üs alma), `CASE ... WHEN ... THEN ... ELSE ... END`, map literalleri `{k: v}`, map projeksiyonu (`p { .prop, k: expr, .* }`), `REDUCE(acc = init, x IN xs | expr)`, liste indeksleme (`xs[i]`) & dilimleme (`xs[a..b]`), liste comprehension (`[x IN xs WHERE ... | ...]`), liste yüklemleri (`ALL`/`ANY`/`NONE`/`SINGLE`), `EXISTS(pattern)` / `EXISTS(expr)` ve Neo4j 5 alt sorgu ifadeleri (`EXISTS { ... }`, `COUNT { ... }`, `COLLECT { ... }`).
- **Projeksiyon, Agregasyon, Fonksiyonlar & Prosedürler:** `RETURN [* | DISTINCT] ... [ORDER BY ... ASC/DESC] [SKIP expr] [LIMIT expr]`; **11 agregasyon formu**; **69 yerleşik fonksiyon** (`acos`, `asin`, `atan`, `atan2`, `radians`, `degrees`, 3-arg `round`, `cosineSimilarity`, `euclideanDistance`, `dotProduct`, `toStringOrNull`, `randomUUID`, `date` ve 7 `apoc.*` fonksiyonu dahil); **19 yerleşik prosedür** (`algo.*`, `db.*` `db.awaitIndexes` dahil ve 7 `apoc.*` prosedürü) + sıfır-klonlu `ProcedureRegistry` / `GraphPlugin` genişletme SDK'sı.
- Her sözcük satır ve sütun bilgisi taşır; tüm sözdizimi hataları `GraphError::Parse { line, column, message }` ile raporlanır ve özyinelemeli ifade derinliği `MAX_EXPR_DEPTH = 64` ile korunur.

---

## 5. Query Planner ve Executor (`crates/graph-engine`)

### 5.1 Logical & Physical Plan Aşamaları
1. **Semantic Analysis, Parameters, `PreparedQuery`, `plan_template` & Binding:** `QueryEngine::prepare` (`PreparedQuery`) lex/parse/AST-çevrimini bir kez yapar; `QueryEngine::plan_template(&store, &prepared)` yalnızca `schema_version` değerine bağlı yeniden kullanılabilir `PhysicalPlan` şablonları (`PropertyIndexSeek { value_param }` + çalışma zamanı `resolve_seek_value`) üretir (`SKIP`/`LIMIT` veya aralık-indeks `$param` koşulu varsa `template_blocked` üzerinden güvenli biçimde `Ok(None)` döner). `WITH` kapsam sıfırlaması, ilişkili `CALL { WITH ... }` ve `EXISTS`/`COUNT`/`COLLECT { ... }` bağlamları ile `$param` plan-zamanı katlanması (`try_eval_const_with_params`) yönetilir.
2. **Cardinality-Aware Anchor Selection & `PropertyIndexJoin`:** Her `MATCH` bileşeni için başlangıç (anchor) düğümü hiyerarşisi: `PropertyIndexSeek` / `MultiPropertyIndexSeek` (`:A|B` tüm label'lar indeksliyken) > `PropertyRangeSeek` (`BTree` aralık indeksi: `<`/`<=`/`>`/`>=`, birleşik aralıklar, `STARTS WITH` önek seek, `$param` sınırları) > en düşük `label_count`'lu `LabelScan` / `MultiLabelScan` (`FastHashSet<NodeId>` streaming tekilleştirme) > `AllNodesScan`. `UNWIND $rows` ve ilişkili `OPTIONAL MATCH` gibi üst satır değişkenine bağlı eşitlik yüklemlerinde `PropertyIndexJoin` (`try_borrow_index_key`) `CartesianProduct` olmadan çalışma zamanı dinamik `(label, property)` indeks araması yapar.
3. **Filter Pushdown, Filter Fusion & `LIMIT` Early-Stop (`optimize_physical_plan`):**
   - Tek değişkene bağlı `WHERE` koşulları ilgili scan/expand operatörlerine itilir; post-expand yüklemler doğrudan `Expand`, `VarLengthExpand` ve `ShortestPath` içine `post_filter` olarak birleştirilir.
   - Arada `Sort`, `Distinct`, `Aggregate`, birleştirilmemiş `Filter` veya mutasyon yoksa `SkipLimit`'ten gelen statik `skip + limit` sınırı `early_limit` olarak alt scan (`PropertyIndexSeek`, `PropertyRangeSeek`, `LabelScan`, `AllNodesScan`), expand ve `Unwind` operatörlerine itilir.
4. **Physical Execution (`Executor::visit_plan`), Graph Algorithms (`algo.rs`) & `PROFILE`:**
   - Salt-okunur boru hatları tek bir yeniden kullanılan `ExecRow`, `&mut ExecCtx` (parametreler + sorgu ömrü boyunca saklanan sıfır-klon `param_lists` + kilitsiz derlenmiş regex önbelleği), inline 4-kenarlı `UsedEdges` ve ödünç alınmış skaler karşılaştırma (`try_borrow_scalar` / `eval_predicate`) ile push tabanlı akar. `UNWIND $param` öğeleri `ExecRow` klonlamadan `BindingValue::ParamElem(list_id, elem_idx)` olarak taşınır.
   - **Streaming Push Agregasyon:** `Aggregate` operatörü akışlı girdiyi doğrudan `GroupKeyStore` (`FastHasher` + 1-girişli `(NodeId, group_idx)` yerellik önbelleği + `CountDistinctSet::{Nodes, Edges}`) içine besler.
   - **Dahili Graf, Vektör & APOC Eklentileri (`src/{algo,apoc,registry}.rs`):** Saf Rust (`unsafe`'sız, sıfır kilitli) `AlgoAndDbPlugin` (`pageRank`, `connectedComponents` tek yönlü çıkış taramalı union-find, `dijkstra`, `triangleCount`, `degree`, `knn` ve `db.*` `db.awaitIndexes` void prosedürü dahil) + `ApocPlugin` (14 APOC fonksiyon/prosedürü: `apoc.convert.*`, `apoc.coll.*`, `apoc.text.*`, `apoc.bitwise.op`, `apoc.create.*`, `apoc.periodic.iterate` bağımsız parça-commit döngüsü, `apoc.cypher.run`, `apoc.export.graphml.all`) ve özel `elc.*` / domain uzantıları için sıfır-klonlu `ArgRef` + `ProcedureRegistry` SDK'sı (`StudioApp::with_engine` ile Studio'ya da bağlanabilir).
   - Sabit 1-hop geçişler: `PhysicalPlan::Expand { input, from_var, to_var, edge_var, direction, rel_types, to_labels, target_bound, edge_properties, post_filter, early_limit }`.
   - Mutasyon/DDL/Transaction/Introspection operatörleri (`CreateOp`, `MergeOp`, `ForeachOp`, `CallSubquery`, `CallProcedure`, `SetOp`, `RemoveOp`, `DeleteOp`, `CreateIndexOp`, `DropIndexOp`, `DropNamedIndexOp`, `CreateConstraintOp`, `DropConstraintOp`, `BeginTransactionOp`, `CommitTransactionOp`, `RollbackTransactionOp`, `ShowOp`, `ShowTransactionsOp`, `TerminateTransactionsOp`) `GraphStore` üzerinden deterministik sırayla uygulanır: üst-düzey `CreateOp` akışlı `visit_plan` + `exec_create` fast path'i ile doğrudan `create_nodes_batch`/`create_edges_batch` kullanır; WAL açıkken ve aktif transaction yokken çoklu-işlem mutasyonları `is_wal_enabled() && !in_transaction() && plan_needs_implicit_tx` ile tek `sync_data()` transaction'ına sarılır (`manages_own_tx = true` prosedürler hariç). `PROFILE` her operatörün gerçek `[rows=N, elapsed_us=T]` ölçümünü `QueryResult::profile` içinde döner.

---

## 6. Graph Studio Gömülü Web UI & Bolt Sunucusu (`crates/graph-studio`)

- **Sıfır Kilitli Özel HTTP/1.1 Keep-Alive & Bolt Aktör Sunucusu (`src/server.rs`):** HTTP (`--port`, varsayılan `7475`) ve Neo4j Bolt (`--bolt-port`, varsayılan `7687`) dinleyicileri `TCP_NODELAY` + 64 KiB `BufReader`/`BufWriter` ve `ServerDispatch::{Http, Bolt}` tek kanallı aktör döngüsünü (`ActorRunner`) paylaşır. İstekler tek iş parçacığında doğrudan `&mut StudioApp` (`&mut InMemoryGraphStore`) üzerinde sırayla işlenir; `Arc<Mutex>`/`Arc<RwLock>` kullanılmaz. Açık bir Bolt `BEGIN` işlemi sürerken diğer HTTP ve Bolt oturumlarının mesajları `deferred: VecDeque<ServerDispatch>` kuyruğunda bekletilip `COMMIT`, `ROLLBACK`, `RESET` veya `BoltTxDropGuard` (ani kopma) anında FIFO sırasıyla yürütülür.
- **Neo4j Bolt v4.4 & v5.0–5.4 İkili Protokolü (`src/bolt/mod.rs`, `src/bolt/packstream.rs`):** PackStream v1 kodlayıcı/çözücü (`Node`, `Edge`, `UnboundRelationship` [Bolt 4 vs Bolt 5 element ID uyumu], `Path` `'P'`, temporal struct fallback), el sıkışma/sürüm uzlaşması, `HELLO`/`LOGON`/`LOGOFF`/`ROUTE`/`TELEMETRY`/`BEGIN`/`RUN`/`PULL`/`DISCARD`/`COMMIT`/`ROLLBACK`/`RESET`/`GOODBYE` mesajları, `NEO4J_AUTH` (`--bolt-auth`) doğrulaması ve `dbms.components()` (`crates/graph-engine/src/algo.rs`) ile standart Neo4j sürücüleriyle plaintext `bolt://` / `neo4j://` uyumluluğu sağlar.
- **REST JSON API & Önbellekler (`src/api.rs`):** `/api/health`, `/api/overview` (`indexes`, `range_indexes`, `constraints`, `wal_bytes` dahil), `/api/query` (`StudioApp::execute_cypher_cached` ve `prepared_cache` [256 girdi: `PreparedQuery` + `schema_version` anahtarlı `plan_template`], `;` içermeyen tekil sorgu fast path'i, `params`, `PROFILE`, `schema_changed`, `409 Conflict` ve sıfır-tahsisli `compact: true` modu [`CompactQueryResponse` / `CompactEvalValue<'a>`]), `/api/explain`, `/api/profile`, `POST`/`DELETE /api/indexes` (`kind: exact|range`), `POST`/`DELETE /api/constraints`, `/api/compact`, `/api/seed`, `/api/clear`, `/api/flush`, `/api/benchmarks`.
- **%100 Offline Gömülü SPA (`static/{index.html,styles.css,app.js}`):** `include_str!` ile tek ikiliye gömülü, koyu/açık temalı, HiDPI force-directed HTML5 Canvas (PageRank dinamik düğüm boyutlandırma, Connected Components topluluk renklendirmesi, Triangle ısı haritası, ışıklı Dijkstra/ShortestPath yol vurgusu, çift tıklamayla komşu genişletme, `+ Node`/`+ Edge`, Inspector düzenleme/silme, PNG dışa aktarma), `$params` çekmeceli Cypher editörü & 24 hazır sorgu, aranabilir 151 girdili Cypher Referans modalı, sıralanabilir Tablo + CSV, `[rows=N, elapsed_us=T]` & `PropertyRangeSeek` vurgulu `EXPLAIN / PROFILE`, `Schema: Indexes & Constraints`, `Compact WAL` ve 28 senaryolu canlı Neo4j karşılaştırma grafikleri.

---

## 7. Performans Hedefleri ve Neo4j Kıyaslama Metodolojisi

| Senaryo | Hedef (`rust-graph-db`, M-serisi / modern x86_64) | Kıyaslama Notu |
|---|---|---|
| Batch 10k / 100k düğüm yazma (`fsync=off`) | > 300k node/s | Neo4j `UNWIND` batch tx (HTTP + JSON ek yükü ayrı not edilir) |
| Batch 10k / 100k kenar yazma (`fsync=off`) | > 200k edge/s | Aynı graf topolojisi ve özellik boyutu |
| Property `SET` ve `DELETE` | < 10 µs / op (in-memory) | Tekil ve toplu senaryo ayrı raporlanır |
| 1-hop / 2-hop / 3-hop filtreli `MATCH` | p99 < 1 ms (10k düğüm grafında tipik derece 5-10) | Sıcak önbellek (warm-up) sonrası p50/p95/p99 |
| WAL `fsync=on` vs `fsync=off` | Batch `fsync=on` tek disk flush maliyeti | Dayanıklılık / hız ödünleşimi şeffaf tablo ile gösterilir |

### Adil Kıyaslama Kuralları
- **Warm-up:** Her senaryo ölçüm öncesi ısınma turlarıyla çalıştırılır (Neo4j JVM JIT + pagecache ısınması, bizim motor CPU cache ısınması).
- **Mimari Ayrım & 3 Yönlü Docker-vs-Docker Kıyaslama:** Rapor tablosunda `rust-graph-db (in-process)`, `rust-graph-db (Docker HTTP, WAL fsync=on, 1536m)` (`bench/docker-compose.compare.yml`, port `7476:7475`) ve `Neo4j 5 CE (Docker HTTP, 1G heap / 512M pagecache, 2g)` yan yana gösterilerek hem gömülü hem de aynı Docker HTTP/JSON/durable-flush yolundaki elma-elma performans açıkça ayrıştırılır (`[profile.release]` altında `lto = "fat"`, `codegen-units = 1`, `opt-level = 3` kullanılır).
- **Regresyon Kapısı:** `benchmarks/baseline.json` dosyasındaki son onaylı ölçümlere göre `% delta` hesaplanır; %5 üzeri gerileme açıkça işaretlenir.
