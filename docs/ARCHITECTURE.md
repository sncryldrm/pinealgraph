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
  - Okuma: `get_node`, `get_edge`, `all_node_ids`, `all_edge_ids`, `nodes_by_label`, `neighbors`, `node_count`, `edge_count`, `label_count`, `degree` ve sıfır-tahsisli `for_each_node_id`, `for_each_node_with_label`, `for_each_neighbor`, `for_each_node_by_property`.
  - Yazma: `create_node`, `create_nodes_batch`, `create_edge`, `create_edges_batch`, `set_node_property`, `set_node_properties`, `remove_node_property`, `add_node_label`, `remove_node_label`, `set_edge_property`, `set_edge_properties`, `remove_edge_property`, `delete_edge`, `delete_node`, `detach_delete_node`, `flush`.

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
- **Kayıt Tipleri (15 tag, `1..=15`):**
  - `CreateNode` (`1`), `CreateNodesBatch` (`2`)
  - `CreateEdge` (`3`), `CreateEdgesBatch` (`4`)
  - `SetNodeProperty` (`5`), `SetNodeProperties` (`6`), `RemoveNodeProperty` (`7`), `AddNodeLabel` (`8`), `RemoveNodeLabel` (`9`)
  - `SetEdgeProperty` (`10`), `SetEdgeProperties` (`11`), `RemoveEdgeProperty` (`12`)
  - `DeleteEdge` (`13`), `DeleteNode` (`14`), `DetachDeleteNode` (`15`)
- **Dayanıklılık Modları (`SyncMode`):**
  - `SyncMode::Fsync` (`fsync=on`): Her tekil veya batch işlemden sonra `File::sync_data()` çağrılır (elektrik kesintisine dayanıklı).
  - `SyncMode::Buffered` (`fsync=off`): İşletim sistemi sayfa önbelleğine yazılır, `flush()` çağrılana kadar `sync_data` ertelenir (yüksek yazma verimi).
- **Crash Recovery:** Açılışta WAL baştan sona okunur, her kaydın CRC32 sağlaması doğrulanır. Dosya sonundaki yarım kalmış (torn write) kayıt güvenli biçimde kesilip log sonuna kadar tutarlı bellek durumu yeniden kurulur; dosya ortasındaki bozulma ise `GraphError::WalCorruption` döndürür.

---

## 4. Cypher Parser ve AST (`crates/graph-cypher`)

Desteklenen Cypher alt kümesi:
- **Yazma:** `CREATE (a:Label {k: v})-[r:TYPE {w: 1}]->(b:Label)` (zincir ve virgülle ayrılmış çoklu kalıplar).
- **Okuma:** `MATCH (a:Person)-[r:KNOWS*1..3]->(b:Person)` (yönlü `->`, `<-`, yönsüz `--`, isteğe bağlı tip `:A|B`, değişken uzunluk `*`, `*2`, `*1..3`, `*..3`, `*2..`).
- **Filtreleme:** `WHERE` — `AND`, `OR`, `NOT`, `=`, `<>` / `!=`, `<`, `<=`, `>`, `>=`, `IS NULL`, `IS NOT NULL`, `CONTAINS`, `STARTS WITH`, `ENDS WITH`, `IN [...]`, parantezli gruplama, aritmetik (`+`, `-`, `*`, `/`, `%`), `id(n)`, `labels(n)`, `type(r)`.
- **Güncelleme ve Silme:** `SET n.prop = expr, n:NewLabel`, `DELETE r, n`, `DETACH DELETE n`.
- **Projeksiyon:** `RETURN [DISTINCT] expr [AS alias], ... [ORDER BY expr [ASC|DESC]] [SKIP n] [LIMIT n]`, temel `COUNT(*)` / `COUNT(expr)` agregasyonu.
- Her sözcük (token) satır ve sütun bilgisi taşır; tüm sözdizimi hataları `GraphError::Parse { line, column, message }` ile raporlanır.

---

## 5. Query Planner ve Executor (`crates/graph-engine`)

### 5.1 Logical & Physical Plan Aşamaları
1. **Semantic Analysis & Binding:** Kalıplardaki değişkenlerin (node/edge/path) kapsamı ve tipleri doğrulanır.
2. **Cardinality-Aware Anchor Selection:** Her `MATCH` bileşeni için başlangıç (anchor) düğümü seçilirken:
   - `WHERE` içinde eşitlik (`a.prop = literal`) ve `(label, key)` ikincil indeksi mevcutsa doğrudan `PropertyIndexSeek` seçilir.
   - Aksi halde `GraphStore::label_count(label)` kullanılarak en küçük kümeden tarama başlatılır (`PropertyIndexSeek` > en düşük kardinaliteli `LabelScan` > `AllNodesScan`).
3. **Filter Pushdown:** Yalnızca tek değişkene bağlı `WHERE` koşulları ilgili scan veya expand operatörünün hemen arkasına itilir; erken eleme (early pruning) sağlanır.
4. **Physical Execution:**
   - Sabit 1-hop geçişler: `PhysicalPlan::Expand { from_var, to_var, edge_var, direction, rel_types, to_labels, target_bound, edge_properties }` (`for_each_neighbor` ile doğrudan tarama).
   - Değişken uzunluklu yollar (`*min..max`): Döngü güvenliği (kenar-izomorfizmi / ziyaret edilen kenar kümesi) korunan derinlik-sınırlı BFS/DFS genişletici.
   - Mutasyon operatörleri (`Create`, `Set`, `Delete`, `DetachDelete`) binding akışı üzerinde uygulanır; `MATCH ... DELETE` gibi birleşik sorgular önce eşleşmeleri toplayıp sonra mutasyonu güvenle uygular.

---

## 6. Performans Hedefleri ve Neo4j Kıyaslama Metodolojisi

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
