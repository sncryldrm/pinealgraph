---
name: storage-and-indexing
description: Depolama katmanına yeni indeks, bellek yapısı veya WAL kayıt tipi ekleme kuralları ve crash-recovery prosedürü.
---

# Skill: Depolama, İndeksleme ve WAL (`storage-and-indexing`)

Bu skill, `crates/graph-storage` içinde veri yapısı, indeks, tekillik kısıtı veya WAL (Write-Ahead Log) değişikliği yaparken uyulması gereken bellek yerleşimi, sahiplik ve dayanıklılık kurallarını tanımlar.

## Ne Zaman Kullanılır?
- Yeni bir ikincil indeks (eşitlik indeksi, `BTreeMap` aralık indeksi) veya kısıt (`UniqueConstraint`) eklerken.
- Yeni bir mutasyon/DDL türü için WAL kayıt formatı genişletirken.
- Komşuluk (adjacency) yerleşimini veya bellek verimliliğini optimize ederken.
- Crash-recovery, compaction veya `fsync` politikasını değiştirirken.

## Gerçek Dosya Haritası ve Semboller
- `crates/graph-core/src/store.rs` — `GraphStore` trait sözleşmesi (`CompactionStats`, `compact_wal`, `schema_version`, `in_transaction`/`begin_transaction`/`commit_transaction`/`rollback_transaction`, `for_each_*`, `create_*_batch`, `has_property_index`/`create_property_index`/`create_named_property_index`/`drop_property_index`/`drop_index_by_name`/`has_named_index`/`list_property_indexes`/`list_named_indexes`, `has_range_index`/`create_range_index`/`create_named_range_index`/`drop_range_index`/`list_range_indexes`/`for_each_node_by_property_range`, `has_unique_constraint`/`create_unique_constraint`/`drop_unique_constraint`/`list_unique_constraints`, `list_labels`, `list_rel_types`, `+ impl<T: GraphStore + ?Sized> GraphStore for &mut T`)
- `crates/graph-core/src/error.rs` — `GraphError::ConstraintViolation { label, property, value }`, `GraphError::TransactionError(String)`
- `crates/graph-storage/src/lib.rs` — Kök re-export'lar (`InMemoryGraphStore`, `StorageConfig`, `SyncMode`, `WalRecord`, `CompactionStats`, vb.)
- `crates/graph-storage/src/config.rs` — `StorageConfig::{in_memory, persistent}`, `SyncMode::{Fsync, Buffered}` (varsayılan: `Fsync`)
- `crates/graph-storage/src/store.rs` — `InMemoryGraphStore` (yoğun arena, interned `rel_type_id` komşuluk listeleri, `FastHashMap` `rel_type_ids`, tek-etiketli/tek-tipli toplu `create_nodes_batch`/`create_edges_batch` fast path'leri, `schema_version: u64` DDL sayacı, canlı yazma + WAL replay için paylaşılan `apply_*` yardımcıları, `property_index`, `range_index`, izole `constraint_index`, `active_tx: Option<Box<ActiveTransaction>>` [`UndoOp`, ertelenmiş `pending_wal`, `in_transaction`/`begin_transaction`/`commit_transaction`/`rollback_transaction`], `*_persisted` DDL yardımcıları, atomik `compact_wal`)
- `crates/graph-storage/src/index.rs` — `FastHasher`/`FastHashMap`, Small-Set `NodeIdSet { Empty, Single(NodeId), Many { ids, positions } }`, `LabelIndex` (`insert_nodes_batch`, `list_counts`), `IndexKey`, `PropertyIndex` (`index_nodes_batch`, `list_indexes`), `OrderedF64`, `OrderedIndexKey`, `DomainRangeMap`, `RangeIndex` (`is_empty_bound_range`)
- `crates/graph-storage/src/wal.rs` — CRC32 korumalı ikili WAL (**25 kayıt tipi** `tag 1..=25`, `WAL_BUF_CAPACITY = 256 KiB`, toplu `append_create_*_batch` ön-ayırma, `WAL_MAGIC`, `WAL_VERSION`, `WAL_HEADER_LEN`, `WAL_FRAME_HEADER_LEN`, `WalRecord`, `WalWriter::{create_fresh, open_append, append_records_atomic, append_compacted_nodes, append_compacted_edges, write_encoded_frame}`, `encode_record`, `decode_record`, ödünç alınmış sıfır-klonlu yazıcılar)
- `crates/graph-storage/tests/storage_tests.rs` — Kapsamlı kalıcılık, eşitlik/aralık indeksi, tekillik kısıtı, ACID transaction/rollback, compaction ve crash-recovery entegrasyon testleri

## Değişmez Mimari Kurallar

1. **Sıfır Pointer / Sıfır Referans Döngüsü:**
   - `Rc`, `RefCell`, ham pointer veya çapraz yaşam süreli referans eklenemez.
   - Tüm indeksler yalnızca `NodeId(u64)` ve `EdgeId(u64)` depolar.
2. **Sıfır Gereksiz Kilit:**
   - Depo doğrudan `&self` ve `&mut self` üzerinden çalışır; `Arc<RwLock<...>>` veya `Arc<Mutex<...>>` eklenemez.
3. **Sıfır `unwrap()` / `expect()` / `unsafe`:**
   - Tüm I/O, sınır kontrolü ve ikili çözümleme `graph_core::Result<T>` döndürür; tüm public tipler `Debug` implement eder (`missing_debug_implementations` ve `panic_in_result_fn` aktif).
4. **Silme Tutarlılığı (Tombstone & İndeks/Kısıt Temizliği):**
   - Bir düğüm veya kenar silindiğinde: arena slotu `None` yapılır, `outgoing`/`incoming`, `label_index`, `property_index`, `range_index` ve `constraint_index` temizlenir.
   - ID'ler asla yeniden kullanılmaz (monotonik `next_node_id`, `next_edge_id`).
   - `delete_node` incident kenar varsa `GraphError::NodeHasIncidentEdges` döner; yalnızca `detach_delete_node` incident kenarları birlikte siler.

## WAL Formatı ve Tag Tablosu (`crates/graph-storage/src/wal.rs`)
- **Başlık (12 bayt):** 8 bayt magic `b"RGDBWAL\0"` + `u32 LE` sürüm `1`.
- **Kayıt Çerçevesi:** `[payload_len: u32 LE][crc32: u32 LE][payload: payload_len bytes]`.
- **Güvenlik Sınırları:** `MAX_FRAME_PAYLOAD_LEN = 256 MiB`, `MAX_LIST_DEPTH = 64`.
- **Kayıt Tag Numaraları (ASLA değiştirme, yalnızca yeni tag ekle):**
  - `1 = CreateNode`, `2 = CreateNodesBatch`, `3 = CreateEdge`, `4 = CreateEdgesBatch`
  - `5 = SetNodeProperty`, `6 = SetNodeProperties`, `7 = RemoveNodeProperty`
  - `8 = AddNodeLabel`, `9 = RemoveNodeLabel`
  - `10 = SetEdgeProperty`, `11 = SetEdgeProperties`, `12 = RemoveEdgeProperty`
  - `13 = DeleteEdge`, `14 = DeleteNode`, `15 = DetachDeleteNode`
  - `16 = CreatePropertyIndex`, `17 = DropPropertyIndex`, `18 = AdvanceNextIds`
  - `19 = CreateRangeIndex`, `20 = DropRangeIndex`
  - `21 = CreateUniqueConstraint`, `22 = DropUniqueConstraint`

## Yeni İndeks / Kısıt Ekleme Prosedürü
1. Tüm 9 düğüm mutasyon noktasını kapsa: `create_node`, `create_nodes_batch`, `set_node_property`, `set_node_properties`, `remove_node_property`, `add_node_label`, `remove_node_label`, `delete_node`, `detach_delete_node` (kullanılmadığında sıfır ek yük için `if !self.<index>.is_empty()` erken çıkışı ekle).
2. Güncelleme mantığını `store.rs` içindeki paylaşılan `apply_*` yardımcılarına bağla ki hem canlı mutasyon hem WAL replay aynı kodu çalıştırsın.
3. Kısıtlarda tüm ön-doğrulamaları (batch içi tekrarlar dahil) WAL yazımı ve bellek mutasyonu *öncesinde* atomik olarak tamamla.
4. Yazma ek yükünü ve okuma kazancını `graph-bench` ile ölç; `%5` yazma regresyonu oluşuyorsa raporla.

## Yeni WAL Kayıt Tipi Ekleme Prosedürü
1. `wal.rs` tag tablosuna yeni benzersiz bir `u8` tag ekle; mevcut `1..=22` tag numaralarını koru.
2. Önce önkoşulları doğrula, ardından `encode_buf` içine ödünç alınmış referanslardan sıfır-klonlu yazıp diske kaydet, sonra `apply_*` ile belleği güncelle (gerçek write-ahead atomikliği).
3. Encode/decode round-trip, yarım yazılmış kuyruk (torn-tail header & payload) kurtarma ve dosya ortası CRC/tag/semantik bozulma testleri ekle.
4. Hem `SyncMode::Fsync` (işlem/batch başına tek `sync_data()`) hem `SyncMode::Buffered` (`BufWriter` + `flush()`) modlarını ve `compact_wal()` sonrasını doğrula.

## Öğrenilen Kurallar ve Tuzaklar
1. **İnterned `rel_type_id` & Self-Loop Tekilleştirmesi (`store.rs`):** `AdjRecord { edge_id, neighbor_id, rel_type_id: u32 }` heap string kovalamadan `u32` karşılaştırması yapar; `Direction::Both` / `degree(..., Both)` içinde `incoming` geçişinde `rec.neighbor_id == node` atlanarak self-loop çift sayımı sıfır tahsisle önlenir.
2. **O(1) Swap-Remove & Eşitlik İndeksinde `2^53` Hassasiyeti (`index.rs`):** `NodeIdSet`, yoğun `Vec<NodeId>` + `HashMap<NodeId, usize>` ile hızlı tarama ve O(1) silme sağlar. `IndexKey::Number(u64)`, `Int`/`Float`/`-0.0` değerlerini kanonikleştirip `i64 > 2^53` için `PropertyValue::eq_cypher` ile kesin doğrulama yapar.
3. **`BTreeMap::range` Panik Koruması & `2^53` Aralık Sınırları (`index.rs`, `store.rs`):** Rust'ın `BTreeMap::range` metodu `lower > upper` veya her ikisi `Excluded` iken `lower == upper` durumunda panik atar; daima önce `is_empty_bound_range` kontrolü yap. `|i| >= 2^53` tam sayılarında `Excluded(Int(i))` sınırı `Included(OrderedF64)` olarak genişletilip sınır kovasında `partial_cmp_cypher` ile doğrulanır; `Float` ve `|i| < 2^53` aralıklarında ek doğrulama gerekmez. `DomainRangeMap` (`bools`/`numbers`/`strings` ayrı `BTreeMap`ler) sayesinde string önek taraması `strings.range::<str, _>` ile sıfır `String` tahsisi yapar. `(Unbounded, Unbounded)` sorguları `List`/`NaN` eşliği için label taramasına düşer.
4. **İzole `constraint_index: PropertyIndex` (`store.rs`):** Tekillik kısıtlarını kullanıcı `property_index`'inden ayrı bir `constraint_index` tablosunda tutmak `DROP INDEX`'in `UNIQUE` kısıtını bozmasını önler, O(1) yazma kontrolü sunar ve kullanıcı indeksi yoksa `for_each_node_by_property` sorgularını da ücretsiz hızlandırır.
5. **Atomik WAL Compaction & Şema Kayıt Sıralaması (`store.rs`, `wal.rs`):** `compact_wal()`, canlı düğüm/kenarları bitişik ID blokları + `AdvanceNextIds` (tag `18`) ile yazıp ardından sıralı biçimde `CreatePropertyIndex` (`16`), `CreateRangeIndex` (`19`) ve `CreateUniqueConstraint` (`21`) yazar ki replay sırasında tek seferlik backfill/doğrulama yapılsın. Geçici dosya adı aynı dizinde `OsString::push(".compact.tmp")`, rename öncesi `flush()` + `sync_data()`, rename sonrası üst dizinde en-iyi-çaba `sync_all()` çağrılır; `AdvanceNextIds` replay'i monotonluk + `Vec::try_reserve` ile OOM'a karşı korunur.
6. **Borrow-Checker & MSRV (`1.78`) Tuzakları:** Backfill döngülerinde `self.nodes` üzerinde doğrudan dolaşmak `&mut` indeks ödünç almalarıyla çakışmayı önler; `Option::is_none_or` (1.82+) yerine `match`/`map_or` kullan.
7. **ACID Transaction Undo Log & Ertelenmiş Atomik WAL (`store.rs`, `wal.rs`):** `active_tx: Option<Box<ActiveTransaction>>` kullanarak transaction dışındaki tüm yazmalarda yalnızca tek null-pointer kontrolü öde ve `pending_wal`'ı yalnızca `self.wal.is_some()` iken doldur. `rollback_transaction()` sırasında `UndoOp` günlüğünü LIFO ters sırada oynattıktan SONRA `nodes`/`outgoing`/`incoming`/`edges` vektörlerini `start_node_len`/`start_edge_len` uzunluğuna kes ki aynı transaction içinde eklenip silinen varlıklar temiz geri alınsın ve rollback sonrası monotonik ID'ler WAL replay ile birebir eşleşsin. `detach_delete_node` anlık görüntüsünde self-loop'ları tek kez yakala (`outgoing[idx]` + `neighbor_id != id` olan `incoming[idx]`), `compact_wal()` çağrısını aktif transaction içinde `GraphError::TransactionError` ile reddet ve `COMMIT` anında `WalWriter::append_records_atomic()` ile tek `sync_data()` yap.
8. **Small-Set `NodeIdSet`, `FastHashMap`, `schema_version` & 256 KiB WAL Tamponu (`index.rs`, `store.rs`, `wal.rs`):** `NodeIdSet`'i `Empty | Single(NodeId) | Many { ids, positions }` yapısına çevirmek tekil değer kovalarında (ör. `uid` unique/equality indekslerinde) düğüm başına `Vec` + `HashMap` tahsisini sıfırlar (`Single <-> Many` geçişi dinamik, yineleme tekil `NodeId` eklemede idempotent). `FastHasher`/`FastHashMap` indeks & `rel_type_ids` arama maliyetini düşürür; tek-etiketli/tek-tipli toplu fast path (`insert_nodes_batch`, `index_nodes_batch`, `create_edges_batch`) tekrarlı `String` hash aramalarını eler; `WAL_BUF_CAPACITY` 256 KiB + ön-rezerve `encode_buf` toplu yazmalarda syscall sayısını azaltır; `schema_version: u64` yalnızca gerçek indeks/kısıt şema değişiminde (no-op `CREATE INDEX IF NOT EXISTS` hariç) artırılarak `StudioApp` şablon plan önbelleğini geçersiz kılar.
9. **Adlandırılmış İndeks Kalıcılığı & `GraphStore for &mut T` (`store.rs`, `wal.rs`):** WAL etiketleri `23=CreateNamedPropertyIndex`, `24=CreateNamedRangeIndex` ve `25=DropNamedIndex` ile adlandırılmış indeksler `named_indexes: BTreeMap<String, (bool, String, String)>` içinde tutulur, transaction `UndoOp` günlüğüyle geri alınır, `compact_wal()` tarafından atomik olarak kalıcılaştırılır ve `SHOW INDEXES` / `CALL db.indexes()` şema sütunlarını bozmadan `drop_index_by_name` ile temizlenir. `graph-core` içindeki `impl<T: GraphStore + ?Sized> GraphStore for &mut T`, `ProcedureContext`'in `&mut dyn GraphStore` üzerinde doğrudan `Planner` ve `Executor` çalıştırmasını sağlar.
