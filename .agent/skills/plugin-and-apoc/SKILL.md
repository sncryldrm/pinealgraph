---
name: plugin-and-apoc
description: Zero-lock/zero-clone Rust Plugin SDK (CypherFunction, CypherProcedure, GraphPlugin), yerleşik 14 APOC fonksiyon/prosedürü ve StudioApp::with_engine entegrasyonu kuralları.
---

# Skill: Eklenti SDK ve Yerleşik APOC (`plugin-and-apoc`)

Bu skill, `rust-graph-db` motoruna özel `elc.*` / domain fonksiyonları ve prosedürleri eklemek (`QueryEngine::register_plugin`, `StudioApp::with_engine`) ile yerleşik 14 APOC fonksiyon/prosedürünün bakım ve genişletme kurallarını tanımlar.

## Ne Zaman Kullanılır?
- Yeni bir özel Cypher fonksiyonu (`fn(...)`) veya prosedürü (`CALL ... YIELD ...` / void `CALL ...`) yazarken veya domain eklentisi (`GraphPlugin`) oluştururken.
- Mevcut `apoc.*` fonksiyon/prosedürlerini genişletirken veya iç içe Cypher / bağımsız toplu transaction mantığı (`apoc.periodic.iterate`) yazarken.
- Özel eklentili bir `QueryEngine`'i `graph-studio` HTTP API'sine (`StudioApp::with_engine`) bağlarken.

## Gerçek Dosya Haritası ve Semboller
- `crates/graph-engine/src/registry.rs`:
  - `ProcedureMode { Read, Write }`
  - `ProcedureOutput { Columns(&'static [&'static str]), Void }`
  - `ArgRef<'a>` — `BindingValue` / `EvalValue` / `PropertyValue` üzerinden sıfır-klonlu ödünç görünüm (`Node(NodeId)`, `Edge(EdgeId)`, `Str(&'a str)`, `Prop`, `Eval`, `from_binding(&binding, &ctx.param_lists)`).
  - `ProcedureValue` — prosedür çıkış hücresi (`Node`, `Edge`, `EdgeList`, `Path`, `Eval`), dönüşte `BindingValue` olarak taşınır ve yalnızca nihai `project_output` anında materialize edilir.
  - `FunctionContext<'a>` (`store(&self) -> &dyn GraphStore`, `compile_regex(&mut self, &str) -> Result<&Regex>`).
  - `ProcedureContext<'a>` (`store()`, `store_mut()`, `stats_mut()`, `registry()`, `config()`, `compile_regex()`, `prepare()`, `plan_template()`, `execute_cypher()`, `execute_cypher_readonly()`, `execute_prepared()`, `execute_prepared_plan()`).
  - Trait'ler & Yardımcılar: `CypherFunction`, `CypherProcedure` (`manages_own_transactions()` dahil), `GraphPlugin`, `FnFunction`, `FnProcedure`, `ProcedureRegistry` (`with_builtins()`, `register_function`, `register_procedure`, `register_plugin`).
  - `ReadOnlyStoreAdapter<'a>(&'a dyn GraphStore)` — `eval_readonly_plan` içinde yazma işlemlerini güvenli reddeden **jenerik-olmayan** salt-okunur sarmalayıcı.
- `crates/graph-engine/src/apoc.rs`:
  - `ApocPlugin` (otomatik olarak `ProcedureRegistry::with_builtins()` içine kayıtlıdır):
    - **7 Fonksiyon:** `apoc.convert.fromJsonList`, `apoc.convert.toJson`, `apoc.coll.toSet`, `apoc.coll.sort`, `apoc.text.join`, `apoc.text.split`, `apoc.bitwise.op`.
    - **4 Yazma Prosedürü:** `apoc.create.addLabels`, `apoc.create.removeLabels`, `apoc.create.setLabels` (diff tabanlı), `apoc.create.relationship`.
    - **3 Gelişmiş Prosedür:** `apoc.periodic.iterate` (`manages_own_transactions = true`, 13 APOC sütunu, `batchSize`/`parallel`/`retries`/`params`/`iterateList`, parça bazlı bağımsız commit/rollback), `apoc.cypher.run` (salt-okunur), `apoc.export.graphml.all` (`stream: true` & dosya yolu).
- `crates/graph-engine/src/algo.rs`:
  - `AlgoAndDbPlugin` — 12 dahili `algo.*` & `db.*` (`db.awaitIndexes` dahil) prosedürünü `ProcedureRegistry`'ye kaydeden eklenti.
- `crates/graph-engine/src/frontend.rs`:
  - `QueryEngine::{with_registry, registry, registry_mut, register_function, register_procedure, register_plugin, with_plugin}`.
- `crates/graph-studio/src/api.rs`:
  - `StudioApp::with_engine(store, engine, baseline_path)` ve `StudioApp::engine_mut()`.

## Eklenti Yazma Örneği (Sıfır Kilit, Sıfır Klon)
```rust
use graph_engine::{
    ArgRef, EvalValue, FnFunction, FunctionContext, GraphPlugin, ProcedureRegistry, QueryEngine,
};

pub struct MyDomainPlugin;

impl GraphPlugin for MyDomainPlugin {
    fn name(&self) -> &str { "my-domain" }

    fn register(&self, registry: &mut ProcedureRegistry) -> graph_core::Result<()> {
        registry.register_function(FnFunction::new(
            "elc.entity.isActiveAtTime",
            |ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]| {
                let Some(nid) = args.first().and_then(ArgRef::as_node_id) else {
                    return Ok(EvalValue::null());
                };
                let Some(ts) = args.get(1).and_then(ArgRef::as_i64) else {
                    return Ok(EvalValue::null());
                };
                let Some(node) = ctx.store().get_node(nid) else {
                    return Ok(EvalValue::from(false));
                };
                let since = node.property("since").and_then(|v| v.as_i64()).unwrap_or(0);
                Ok(EvalValue::from(ts >= since))
            },
        ))?;
        Ok(())
    }
}

let engine = QueryEngine::new().with_plugin(MyDomainPlugin)?;
```

## Öğrenilen Kurallar ve Tuzaklar
1. **`ReadOnlyStoreAdapter` Jenerik Olmamalıdır (`E0275` Özyineleme Sınırı):** `eval_readonly_plan<S: GraphStore>` içinden `ReadOnlyStoreAdapter(&dyn GraphStore)` yerine jenerik `ReadOnlyStoreAdapter<S>` geçmek `exists` / `eval_predicate` monomorphization zincirinde sonsuz `ReadOnlyStoreAdapter<'_, ReadOnlyStoreAdapter<'_, ...>>` tipi üreterek `rustc` `E0275` taşmasına yol açar. Daima somut `ReadOnlyStoreAdapter<'a>(&'a dyn GraphStore)` kullan.
2. **Ayrık Alan Ödünç Alma (`ArgRef::from_binding`):** `eval_function` ve `exec_call_procedure` hem `ExecCtx::param_lists`'ten sıfır-klonlu argüman ödünç alır hem `&mut ctx.regex_cache` ile `FunctionContext`/`ProcedureContext` kurar. `ArgRef::from_binding` yalnızca `&'a [ParamListRef<'a>]` almalıdır ki Rust borrow checker iki alanı ayrık sayıp çakışmayı sıfırlasın.
3. **Çift Endireksiyon Yerine Somut `&mut dyn GraphStore` + Tekrar Kullanılan Satır Tamponu (`exec_call_procedure`, `algo.rs`):** 10k+ satır döndüren `CALL` prosedürlerinde her satır için geçici `Vec<Option<BindingValue>>` ayırmak ve gereksiz yere `merged.bindings` haritasına kopyalamak belirgin gecikme ekler; `row_scratch: Vec<BindingValue>` yeniden kullan ve `project_output && where_clause.is_none()` hızlı yolunda doğrudan `row.projected` oluştur.
4. **`apoc.periodic.iterate` Rollback İstatistiği & Açık TX Koruması:** `ProcedureContext::execute_prepared_plan` başarı veya başarısızlık anında `res.stats`'ı `self.stats`'a ekler; başarısız bir batch geri alındığında (rollback) iptal edilen istatistiklerin sızmaması için `initial_outer_stats` saklanıp yalnızca commitlenmiş `committed_stats` eklenir. Ayrıca `ctx.store().in_transaction()` true iken `apoc.periodic.iterate` `GraphError::TransactionError` ile erken reddedilir.
5. **Sabit `OnceLock` Yerleşik Kayıt Defteri:** Tek başına `Planner::new()` / `Executor::new()` çağrıları `ProcedureRegistry::default_builtins()` (`OnceLock`) üzerinden kilitsiz olarak tüm `algo.*`, `db.*` ve `apoc.*` kayıtlarını paylaşır; özel eklentiler `QueryEngine::new()` üzerinde taşınır.
