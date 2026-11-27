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
  - Okuma & Meta Veri: `get_node`, `get_edge`, `all_node_ids`, `all_edge_ids`, `nodes_by_label`, `neighbors`, `node_count`, `edge_count`, `label_count`, `degree`, `has_property_index`, `list_labels`, `list_rel_types`, `list_property_indexes` ve sıfır-tahsisli `for_each_node_id`, `for_each_node_with_label`, `for_each_neighbor`, `for_each_node_by_property`.
  - Yazma, İndeks DDL & Bakım: `create_node`, `create_nodes_batch`, `create_edge`, `create_edges_batch`, `set_node_property`, `set_node_properties`, `remove_node_property`, `add_node_label`, `remove_node_label`, `set_edge_property`, `set_edge_properties`, `remove_edge_property`, `delete_edge`, `delete_node`, `detach_delete_node`, `create_property_index`, `drop_property_index`, `flush`, `compact_wal` (`CompactionStats`).

---

## 3. Depolama, İndeksleme ve WAL (`crates/graph-storage`)

### 3.1 Bellek Yerleşimi
- **Varlık Arenaları:** `nodes: Vec<Option<Node>>` ve `edges: Vec<Option<Edge>>`. `id.as_u64() as usize` ile $O(1)$ doğrudan erişim.
- **Komşuluk İndeksleri:**
  - `outgoing: Vec<Vec<AdjRecord>>` (`NodeId` ile indekslenmiş giden kenarlar).
  - `incoming: Vec<Vec<AdjRecord>>` (`NodeId` ile indekslenmiş gelen kenarlar).
  - Yönsüz (`Direction::Both`) sorgular giden ve gelen listeleri birleştirerek (self-loop tekilleştirmesiyle) $O(\deg(v))$ sürede yanıtlar.
- **Label İndeksi:** `label_index: HashMap<String, Vec<NodeId>>` (veya sıralı/swap-remove destekli set) ile `MATCH (n:Person)` sorguları tüm grafı taramak yerine yalnızca ilgili label'daki düğümleri tarar.
- **İkincil Property İndeksi:** İsteğe bağlı `(label, property_key)` -> `HashMap<IndexKey, Vec<NodeId>>` eşitlik indeksi; `GraphStore::for_each_node_by_property` üzerinden executor tarafından şeffaf biçimde kullanılır.

### 3.2 WAL (Write-Ahead Log) Formatı ve Kurtarma
Kalıcılık etkinleştirildiğinde (`StorageConfig::persistent(path, SyncMode)`):
- **Dosya Başlığı:** 8 bayt magic (`b"RGDBWAL\0"`) + `u32` format sürümü (`1`).
- **Kayıt Çerçevesi (Frame):**
  ```text
  [payload_len: u32 LE][crc32: u32 LE][payload: payload_len bytes]
  ```
- **Kayıt Tipleri (18 tag, `1..=18`):**
  - `CreateNode` (`1`), `CreateNodesBatch` (`2`)
  - `CreateEdge` (`3`), `CreateEdgesBatch` (`4`)
  - `SetNodeProperty` (`5`), `SetNodeProperties` (`6`), `RemoveNodeProperty` (`7`), `AddNodeLabel` (`8`), `RemoveNodeLabel` (`9`)
  - `SetEdgeProperty` (`10`), `SetEdgeProperties` (`11`), `RemoveEdgeProperty` (`12`)
  - `DeleteEdge` (`13`), `DeleteNode` (`14`), `DetachDeleteNode` (`15`)
  - `CreatePropertyIndex` (`16`), `DropPropertyIndex` (`17`), `AdvanceNextIds` (`18`)
- **Dayanıklılık Modları (`SyncMode`):**
  - `SyncMode::Fsync` (`fsync=on`): Her tekil veya batch işlemden sonra `File::sync_data()` çağrılır (elektrik kesintisine dayanıklı).
  - `SyncMode::Buffered` (`fsync=off`): İşletim sistemi sayfa önbelleğine yazılır, `flush()` çağrılana kadar `sync_data` ertelenir (yüksek yazma verimi).
- **Atomik WAL Compaction (`compact_wal`):** Canlı düğüm/kenarları bitişik ID blokları + tombstone boşlukları için `AdvanceNextIds` (monotonik ID garantisi) ve kalıcı `CreatePropertyIndex` kayıtlarıyla aynı dizindeki `<wal_path>.compact.tmp` dosyasına yazar, `sync_data()` sonrası POSIX atomik `rename` ile canlı WAL'ın yerine koyar.
- **Crash Recovery:** Açılışta WAL baştan sona okunur, her kaydın CRC32 sağlaması doğrulanır. Dosya sonundaki yarım kalmış (torn write) kayıt güvenli biçimde kesilip log sonuna kadar tutarlı bellek durumu yeniden kurulur; dosya ortasındaki bozulma ise `GraphError::WalCorruption` döndürür.

---

## 4. Cypher Parser ve AST (`crates/graph-cypher`)

Desteklenen kapsamlı Cypher alt kümesi (**62 case-insensitive anahtar sözcük**):
- **Yazma, Upsert ve Döngüsel Mutasyon:** `CREATE`, `MERGE <pattern> [ON CREATE SET ...] [ON MATCH SET ...]`, `FOREACH (x IN list | ...)`, `SET n.prop = expr`, `SET n:Label`, `SET n += {k: v}`, `SET n = {k: v}`, `REMOVE n.prop, n:Label`, `DELETE`, `DETACH DELETE`.
- **Okuma, Alt Sorgular ve Profilleme:** `MATCH`, `OPTIONAL MATCH`, `WITH [DISTINCT] ... [ORDER BY] [SKIP] [LIMIT] [WHERE]`, `UNWIND expr AS var`, `CALL { <subquery> }` (ilişkili/ilişkisiz + `UNION`), `UNION` / `UNION ALL`, `EXPLAIN <query>`, `PROFILE <query>`, `shortestPath(...)` ve `allShortestPaths(...)`, yönlü/yönsüz/değişken uzunluklu (`*`, `*2`, `*1..3`, `*..3`, `*2..`) ve çoklu tip (`:A|B`) kalıplar.
- **DDL ve Introspection:** `CREATE INDEX [name] [IF NOT EXISTS] FOR (n:Label) ON (n.prop)`, `DROP INDEX [name] [IF EXISTS] FOR (n:Label) ON (n.prop)`, `SHOW INDEXES`, `SHOW LABELS`, `SHOW RELATIONSHIP TYPES`.
- **İfadeler, Parametreler ve Operatörler:** `$param` parametreleri, `AND`, `OR`, `XOR`, `NOT`, `=`, `<>` / `!=`, `<`, `<=`, `>`, `>=`, `=~` (regex), `IS [NOT] NULL`, `CONTAINS`, `STARTS WITH`, `ENDS WITH`, `IN`, aritmetik (`+`, `-`, `*`, `/`, `%`, `^` üs alma), `CASE ... WHEN ... THEN ... ELSE ... END`, map literalleri `{k: v}`, map projeksiyonu (`p { .prop, k: expr, .* }`), `REDUCE(acc = init, x IN xs | expr)`, liste indeksleme (`xs[i]`) & dilimleme (`xs[a..b]`), liste comprehension (`[x IN xs WHERE ... | ...]`), liste yüklemleri (`ALL`/`ANY`/`NONE`/`SINGLE`), `EXISTS(pattern)` / `EXISTS(expr)`.
- **Projeksiyon, Agregasyon & Fonksiyonlar:** `RETURN [* | DISTINCT] ... [ORDER BY ... ASC/DESC] [SKIP expr] [LIMIT expr]`; **11 agregasyon formu** (`COUNT(*)`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `COLLECT`, `stDev`, `stDevP`, `percentileDisc`, `percentileCont` + `DISTINCT` ve `GROUP BY`); **51 yerleşik** skaler/varlık/yol/metin/liste/matematik fonksiyonu.
- Her sözcük satır ve sütun bilgisi taşır; tüm sözdizimi hataları `GraphError::Parse { line, column, message }` ile raporlanır ve özyinelemeli ifade derinliği `MAX_EXPR_DEPTH = 64` ile korunur.

---

## 5. Query Planner ve Executor (`crates/graph-engine`)

### 5.1 Logical & Physical Plan Aşamaları
1. **Semantic Analysis, Parameters & Binding:** Kalıplardaki değişkenlerin kapsamı doğrulanır; `WITH` kapsam sıfırlaması, ilişkili `CALL { WITH ... }` bağlamları, `EXISTS` dış değişkenleri ve bilinen `$param` değerlerinin plan-zamanı katlanması (`try_eval_const_with_params`) yönetilir.
2. **Cardinality-Aware Anchor Selection:** Her `MATCH` bileşeni için başlangıç (anchor) düğümü seçilirken:
   - `WHERE` içinde eşitlik (`a.prop = literal` veya `$param`) ve `(label, key)` ikincil indeksi mevcutsa doğrudan `PropertyIndexSeek` seçilir.
   - Aksi halde `GraphStore::label_count(label)` kullanılarak en küçük kümeden tarama başlatılır (`PropertyIndexSeek` > en düşük kardinaliteli `LabelScan` > `AllNodesScan`).
3. **Filter Pushdown, Filter Fusion & `LIMIT` Early-Stop (`optimize_physical_plan`):**
   - Tek değişkene bağlı `WHERE` koşulları ilgili scan/expand operatörlerine itilir; post-expand yüklemler doğrudan `Expand`, `VarLengthExpand` ve `ShortestPath` içine `post_filter` olarak birleştirilir.
   - Arada `Sort`, `Distinct`, `Aggregate`, birleştirilmemiş `Filter` veya mutasyon yoksa `SkipLimit`'ten gelen statik `skip + limit` sınırı `early_limit` olarak alt scan, expand ve `Unwind` operatörlerine itilerek hedef satır sayısına ulaşıldığında yürütme anında durdurulur.
4. **Physical Execution (`Executor::visit_plan`) & `PROFILE`:**
   - Salt-okunur scan/filter/expand/var-length/shortestPath/bindPath/unwind boru hatları tek bir yeniden kullanılan `ExecRow`, `&mut ExecCtx` (parametreler + kilitsiz derlenmiş regex önbelleği), inline 4-kenarlı `UsedEdges` ve ödünç alınmış skaler karşılaştırma (`try_borrow_scalar` / `eval_predicate`) ile push tabanlı akar.
   - **Streaming Push Agregasyon:** `Aggregate` operatörü akışlı girdiyi doğrudan `GroupKeyStore` (`FastHasher` + 1-girişli `(NodeId, group_idx)` yerellik önbelleği + `CountDistinctSet::{Nodes, Edges}`) içine besleyerek `Node`/`Edge` klonlamadan gruplama yapar.
   - Sabit 1-hop geçişler: `PhysicalPlan::Expand { input, from_var, to_var, edge_var, direction, rel_types, to_labels, target_bound, edge_properties, post_filter, early_limit }` (`for_each_neighbor` ile doğrudan tarama).
   - Değişken uzunluklu yollar (`*min..max`): Kenar-izomorfizmi koruyan yığın-güvenli iteratif DFS; `shortestPath(...)` ve `allShortestPaths(...)` için gerçek BFS en kısa yol arayıcı (`ShortestPathMode::{Single, All}`).
   - Mutasyon/DDL/Introspection operatörleri (`CreateOp`, `MergeOp`, `ForeachOp`, `CallSubquery`, `SetOp`, `RemoveOp`, `DeleteOp`, `CreateIndexOp`, `DropIndexOp`, `ShowOp`) `GraphStore` üzerinden deterministik sırayla uygulanır; `PROFILE` her operatörün gerçek `[rows=N, elapsed_us=T]` ölçümünü `QueryResult::profile` içinde döner.

---

## 6. Graph Studio Gömülü Web UI (`crates/graph-studio`)

- **Sıfır Kilitli HTTP Sunucu (`tiny_http`):** İstekler tek döngüde doğrudan `&mut InMemoryGraphStore` ve `QueryEngine` sahibi `StudioApp` üzerinden işlenir; `Arc<Mutex>`/`Arc<RwLock>` kullanılmaz.
- **REST JSON API:** `/api/health`, `/api/overview` (`wal_bytes` dahil), `/api/query` (`params` & `PROFILE` destekli), `/api/explain` (`params` destekli), `/api/profile`, `POST`/`DELETE /api/indexes`, `/api/compact`, `/api/seed`, `/api/clear`, `/api/flush`, `/api/benchmarks`.
- **%100 Offline Gömülü SPA (`static/{index.html,styles.css,app.js}`):** `include_str!` ile tek ikiliye gömülü, koyu/açık temalı, HiDPI force-directed HTML5 Canvas (çift tıklamayla komşu genişletme, `+ Node`/`+ Edge` oluşturma, Inspector içi düzenleme/silme, PNG dışa aktarma), `$params` JSON çekmeceli Cypher editörü & 15 hazır sorgu, aranabilir 124 girdili Cypher Referans modalı, sıralanabilir Tablo + CSV dışa aktarma, `[rows=N, elapsed_us=T]` vurgulu `EXPLAIN / PROFILE` plan ağacı, `Compact WAL`, ikincil indeks yöneticisi ve 24 senaryolu canlı Neo4j karşılaştırma grafikleri.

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
- **Mimari Ayrım:** Rapor tablosunda `rust-graph-db (in-process)` ile `Neo4j 5 CE (HTTP/Bolt client-server)` yan yana gösterilir ve protokol/serileştirme ek yükü dipnotla ayrıştırılır.
- **Regresyon Kapısı:** `benchmarks/baseline.json` dosyasındaki son onaylı ölçümlere göre `% delta` hesaplanır; %5 üzeri gerileme açıkça işaretlenir.
