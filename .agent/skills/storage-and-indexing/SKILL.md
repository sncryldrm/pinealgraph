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

## Etkilenen Dosya Yolları
- `crates/graph-core/src/store.rs` (`GraphStore` trait sözleşmesi)
- `crates/graph-storage/src/store.rs` (in-memory arena ve indeks koordinasyonu)
- `crates/graph-storage/src/wal.rs` (ikili WAL yazıcı/okuyucu, CRC32 doğrulama, `SyncMode`)
- `crates/graph-storage/src/index.rs` (label ve property indeksleri)
- `crates/graph-bench/benches/` ve `crates/graph-bench/src/` (yazma/okuma ve `fsync` benchmark'ları)

## Değişmez Mimari Kurallar

1. **Sıfır Pointer / Sıfır Referans Döngüsü:**
   - `Rc`, `RefCell`, ham pointer veya çapraz yaşam süreli referans eklenemez.
   - Tüm indeksler yalnızca `NodeId(u64)` ve `EdgeId(u64)` depolar.
2. **Sıfır Gereksiz Kilit:**
   - Depo doğrudan `&self` ve `&mut self` üzerinden çalışır; `Arc<RwLock<...>>` eklenemez.
3. **Sıfır `unwrap()` / `expect()` / `unsafe`:**
   - Tüm I/O, sınır kontrolü ve ikili çözümleme `graph_core::Result<T>` döndürür.
4. **Silme Tutarlılığı (Tombstone & İndeks Temizliği):**
   - Bir düğüm veya kenar silindiğinde: arena slotu `None` yapılır, hem `outgoing` hem `incoming` komşuluk listeleri temizlenir, label ve property indekslerinden çıkarılır.
   - ID'ler asla yeniden kullanılmaz (monotonic `next_node_id`, `next_edge_id`).
   - `delete_node` çağrıldığında incident kenar varsa `GraphError::NodeHasIncidentEdges` döndürülür; yalnızca `detach_delete_node` incident kenarları birlikte siler.

## Yeni İndeks Ekleme Prosedürü
1. İndeksin tüm mutasyon noktalarını listele: `create_node`, `create_nodes_batch`, `set_node_property`, `remove_node_property`, `add_node_label`, `remove_node_label`, `delete_node`, `detach_delete_node` (veya kenar karşılıkları).
2. İndeks güncellemesini hem canlı mutasyon yoluna hem de WAL replay yoluna (tercihen aynı dahili `apply_*` yardımcılarına) bağla ki recovery sonrası indeks tutarsızlığı oluşmasın.
3. `GraphStore` üzerinde gerekiyorsa sıfır-tahsisli `for_each_*` erişim noktası sun.
4. İndeksin yazma ek yükünü ve sorgu hızlanmasını `graph-bench` ile ölç; `%5` yazma regresyonu oluşuyorsa raporla.

## Yeni WAL Kayıt Tipi Ekleme Prosedürü
1. `wal.rs` içindeki kayıt etiket (`u8` tag) tablosuna yeni benzersiz bir tag ekle; mevcut tag numaralarını asla değiştirme.
2. Çerçeveleme formatını koru: `[len: u32 LE][crc32: u32 LE][payload]`.
3. Encode + Decode round-trip birim testi, crash-recovery (yarım yazılmış son kayıt) testi ve bozuk CRC testi ekle.
4. `SyncMode::Fsync` ve `SyncMode::Buffered` davranışlarının her ikisini de test et.
5. Batch işlemlerde tüm batch tek WAL flush/`sync_data` ile yazılmalı; her öğe için ayrı `fsync` yapılmamalıdır.

## Kendini Güncelleme (Zorunlu)
- Yeni bir indeks yapısı, WAL sürümü veya bellek optimizasyonu eklendiğinde bu `SKILL.md` dosyasını gerçek dosya yolları, veri yapısı kararları ve ölçülen etkilerle güncelle.

## Öğrenilen Kurallar ve Tuzaklar
- *(Faz 1/2 implementasyonu tamamlandıkça gerçek dosya yolları, WAL tag tablosu ve bellek/indeks notları buraya işlenecektir.)*
