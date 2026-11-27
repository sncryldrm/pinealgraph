---
name: storage-and-indexing
description: Depolama katmanına yeni indeks, bellek yapısı veya WAL kayıt tipi ekleme kuralları ve crash-recovery prosedürü.
---

# Skill: Depolama, İndeksleme ve WAL (`storage-and-indexing`)

Bu skill, `crates/graph-storage` içinde veri yapısı, indeks veya WAL (Write-Ahead Log) değişikliği yaparken uyulması gereken bellek yerleşimi, sahiplik ve dayanıklılık kurallarını tanımlar.

## Ne Zaman Kullanılır?
- Yeni bir ikincil indeks (property indeksi, ilişki tipi indeksi, aralık indeksi) eklerken.
- Yeni bir mutasyon türü için WAL kayıt formatı genişletirken.
- Komşuluk (adjacency) yerleşimini veya bellek verimliliğini optimize ederken.
- Crash-recovery veya `fsync` politikasını değiştirirken.

## Gerçek Dosya Haritası ve Semboller
- `crates/graph-core/src/store.rs` — `GraphStore` trait sözleşmesi (`CompactionStats`, `compact_wal`, `for_each_*`, `create_*_batch`, `has_property_index`, `create_property_index`, `drop_property_index`, `list_labels`, `list_rel_types`, `list_property_indexes`, `for_each_node_by_property`)
- `crates/graph-storage/src/lib.rs` — Kök re-export'lar (`InMemoryGraphStore`, `StorageConfig`, `SyncMode`, `WalRecord`, `CompactionStats`, vb.)
- `crates/graph-storage/src/config.rs` — `StorageConfig::{in_memory, persistent}`, `SyncMode::{Fsync, Buffered}` (varsayılan: `Fsync`)
- `crates/graph-storage/src/store.rs` — `InMemoryGraphStore` (yoğun arena, interned `rel_type_id` komşuluk listeleri, canlı yazma + WAL replay için paylaşılan `apply_*` yardımcıları, `create_property_index`, `drop_property_index`, `create_property_index_persisted`, `drop_property_index_persisted`, `compact_wal`, `GraphStore` indeks/meta veri metodları `list_labels`/`list_property_indexes`)
- `crates/graph-storage/src/index.rs` — `NodeIdSet`, `LabelIndex` (`list_counts`), `IndexKey`, `PropertyIndex` (`list_indexes`)
- `crates/graph-storage/src/wal.rs` — CRC32 korumalı ikili WAL (`WAL_MAGIC`, `WAL_VERSION`, `WAL_HEADER_LEN`, `WAL_FRAME_HEADER_LEN`, `WalRecord`, `WalWriter::{create_fresh, open_append, append_compacted_nodes, append_compacted_edges}`, `encode_record`, `decode_record`, ödünç alınmış sıfır-klonlu yazıcılar)
- `crates/graph-storage/tests/storage_tests.rs` — Kapsamlı kalıcılık, indeks ve crash-recovery entegrasyon testleri

## Değişmez Mimari Kurallar

1. **Sıfır Pointer / Sıfır Referans Döngüsü:**
   - `Rc`, `RefCell`, ham pointer veya çapraz yaşam süreli referans eklenemez.
   - Tüm indeksler yalnızca `NodeId(u64)` ve `EdgeId(u64)` depolar.
2. **Sıfır Gereksiz Kilit:**
   - Depo doğrudan `&self` ve `&mut self` üzerinden çalışır; `Arc<RwLock<...>>` veya `Arc<Mutex<...>>` eklenemez.
3. **Sıfır `unwrap()` / `expect()` / `unsafe`:**
   - Tüm I/O, sınır kontrolü ve ikili çözümleme `graph_core::Result<T>` döndürür; tüm public tipler `Debug` implement eder (`missing_debug_implementations` ve `panic_in_result_fn` aktif).
4. **Silme Tutarlılığı (Tombstone & İndeks Temizliği):**
   - Bir düğüm veya kenar silindiğinde: arena slotu `None` yapılır, hem `outgoing` hem `incoming` komşuluk listeleri temizlenir, label ve property indekslerinden çıkarılır.
   - ID'ler asla yeniden kullanılmaz (monotonik `next_node_id`, `next_edge_id`).
   - `delete_node` çağrıldığında incident kenar varsa `GraphError::NodeHasIncidentEdges` döndürülür; yalnızca `detach_delete_node` incident kenarları birlikte siler.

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

## Yeni İndeks Ekleme Prosedürü
1. İndeksin tüm mutasyon noktalarını listele: `create_node`, `create_nodes_batch`, `set_node_property`, `set_node_properties`, `remove_node_property`, `add_node_label`, `remove_node_label`, `delete_node`, `detach_delete_node` (veya kenar karşılıkları).
2. Güncelleme mantığını doğrudan `store.rs` içindeki paylaşılan `apply_*` yardımcılarına bağla ki hem canlı mutasyon hem WAL replay aynı kodu çalıştırsın.
3. Gerekirse `GraphStore` üzerinde sıfır-tahsisli `for_each_*` erişim noktası sun.
4. Yazma ek yükünü ve okuma kazancını `graph-bench` ile ölç; `%5` yazma regresyonu oluşuyorsa raporla.

## Yeni WAL Kayıt Tipi Ekleme Prosedürü
1. `wal.rs` tag tablosuna yeni benzersiz bir `u8` tag ekle; mevcut 1..=18 tag numaralarını koru.
2. Önce önkoşulları doğrula, ardından `encode_buf` içine ödünç alınmış referanslardan sıfır-klonlu yazıp diske kaydet, sonra `apply_*` ile belleği güncelle (gerçek write-ahead atomikliği).
3. Encode/decode round-trip, yarım yazılmış kuyruk (torn-tail header & payload) kurtarma ve dosya ortası CRC/tag/semantik bozulma testleri ekle.
4. Hem `SyncMode::Fsync` (işlem/batch başına tek `sync_data()`) hem `SyncMode::Buffered` (`BufWriter` + `flush()`) modlarını doğrula.

## Kendini Güncelleme (Zorunlu)
- Yeni bir indeks yapısı, WAL sürümü veya bellek optimizasyonu eklendiğinde bu `SKILL.md` dosyasını gerçek dosya yolları, veri yapısı kararları ve ölçülen etkilerle güncelle.

## Öğrenilen Kurallar ve Tuzaklar
1. **İnterned `rel_type_id` ile Sıfır-Kovalama Komşuluk Filtresi (`store.rs`):** `AdjRecord { edge_id, neighbor_id, rel_type_id: u32 }` ilişki tiplerini `u32` olarak intern'ler; böylece `for_each_neighbor(..., Some(rt), ...)` kenar arenasına (`edges[edge_id]`) veya heap string'e dokunmadan tek `u32` karşılaştırması yapar.
2. **Self-Loop Tekilleştirmesi (`store.rs`):** `Direction::Both` taramasında ve `degree(..., Direction::Both)` hesabında `incoming` geçişinde `rec.neighbor_id == node` olan kayıtları atlamak sıfır bellek tahsisiyle self-loop çift sayımını önler.
3. **O(1) Swap-Remove + Hızlı Dilim Taraması (`index.rs`):** `NodeIdSet`, yoğun `Vec<NodeId>` ile `HashMap<NodeId, usize>` konum tablosunu birleştirir; `create_nodes_batch` öncesi label başına kapasite rezervasyonu yapar.
4. **İkincil İndekste Cypher Sayısal Eşitlik ve `2^53` Hassasiyeti (`index.rs`, `store.rs`):** `PropertyIndex`, `label -> key -> IndexKey -> NodeIdSet` iç içe haritasıyla `has_property_index` ve `lookup` çağrılarını sıfır tahsisle yapar. `IndexKey::Number(u64)`, `Int`, `Float` ve `-0.0` değerlerini kanonik `f64` bitlerine indirger; ancak `i64 > 2^53` hassasiyet kaybını önlemek için sayısal ve liste eşleşmelerinde `PropertyValue::eq_cypher` ile kesin doğrulama yapar.
5. **Borrow-Checker ve MSRV (`1.78`) Tuzakları:** `create_property_index` backfill döngüsünde `&self` yardımcı metod çağırmak yerine doğrudan `self.nodes` üzerinde dolaşmak `&mut self.property_index` ödünç almasıyla çakışmayı önler. `rust-version = "1.78"` uyumluluğu için `Option::is_none_or` (1.82+) yerine `match` / `map_or` kullan.
6. **Atomik WAL Compaction & Kalıcı İndeks Sıralaması (`store.rs`, `wal.rs`):** `compact_wal()` canlı düğüm/kenarları bitişik ID blokları + tombstone boşlukları için `AdvanceNextIds` (kuyruk boşlukları dahil) ile yazar ve `CreatePropertyIndex` (tag `16`) kayıtlarını canlı varlıklardan *sonra* ekler ki replay sırasında her düğüm için artımlı güncelleme yerine indeks başına tek seferlik backfill yapılsın.
7. **Compaction Crash-Safety & OOM Savunması (`wal.rs`, `store.rs`):** Geçici dosya adını aynı dizinde `OsString::push(".compact.tmp")` ile oluştur (`fs::rename` POSIX atomikliği için), rename öncesi `flush()` + `sync_data()`, rename sonrası üst dizinde en-iyi-çaba `sync_all()` çağır. `AdvanceNextIds` replay sırasında monotonluk doğrulaması + `Vec::try_reserve` ile bozuk kayıttan kaynaklı OOM'u engelle.
