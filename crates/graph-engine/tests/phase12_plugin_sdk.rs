use graph_core::{GraphError, PropertyValue};
use graph_engine::{
    ArgRef, CypherProcedure, EvalValue, FnFunction, FnProcedure, FunctionContext, GraphPlugin,
    ProcedureContext, ProcedureMode, ProcedureOutput, ProcedureRegistry, ProcedureValue,
    QueryEngine, QueryParams,
};
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use std::fmt::Debug;
use tempfile::TempDir;

fn ok<T, E: Debug>(res: Result<T, E>) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("unexpected error in test: {err:?}"),
    }
}

struct ElcDemoPlugin;

impl GraphPlugin for ElcDemoPlugin {
    fn name(&self) -> &str {
        "elc-demo"
    }

    fn register(&self, registry: &mut ProcedureRegistry) -> graph_core::Result<()> {
        registry.register_function(FnFunction::new(
            "elc.entity.isActiveAtTime",
            |ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]| {
                if args.len() != 2 {
                    return Err(GraphError::Execution(
                        "elc.entity.isActiveAtTime expects 2 arguments".to_owned(),
                    ));
                }
                let Some(node_id) = args[0].as_node_id() else {
                    return Ok(EvalValue::null());
                };
                let Some(ts) = args[1].as_i64() else {
                    return Ok(EvalValue::null());
                };
                let Some(node) = ctx.store().get_node(node_id) else {
                    return Ok(EvalValue::from(false));
                };
                let valid_from = node
                    .property("valid_from")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(i64::MIN);
                let valid_to = node
                    .property("valid_to")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(i64::MAX);
                Ok(EvalValue::from(ts >= valid_from && ts <= valid_to))
            },
        ))?;

        registry.register_function(FnFunction::new(
            "com.siemens.gemini.procedure.generateUUIDFromAttributes",
            |_ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]| {
                let mut joined = String::new();
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 {
                        joined.push('|');
                    }
                    if let Some(s) = arg.as_str() {
                        joined.push_str(s);
                    }
                }
                // Deterministic 64-bit FNV-1a formatted tag for test verification.
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                for b in joined.as_bytes() {
                    h ^= u64::from(*b);
                    h = h.wrapping_mul(0x0100_0000_01b3);
                }
                Ok(EvalValue::from(format!("uuid-{h:016x}")))
            },
        ))?;

        registry.register_function(FnFunction::new(
            "elc.test.regexMatch",
            |ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]| {
                let Some(text) = args.first().and_then(ArgRef::as_str) else {
                    return Ok(EvalValue::null());
                };
                let Some(pat) = args.get(1).and_then(ArgRef::as_str) else {
                    return Ok(EvalValue::null());
                };
                let re = ctx.compile_regex(pat)?;
                Ok(EvalValue::from(re.is_match(text)))
            },
        ))?;

        // Write procedure yielding `node`.
        registry.register_procedure(FnProcedure::new(
            "elc.tag.markLabel",
            ProcedureMode::Write,
            ProcedureOutput::Columns(&["node"]),
            |ctx: &mut ProcedureContext<'_>, args: &[ArgRef<'_>]| {
                let Some(node_id) = args.first().and_then(ArgRef::as_node_id) else {
                    return Err(GraphError::TypeError("expected Node".to_owned()));
                };
                let Some(label) = args.get(1).and_then(ArgRef::as_str) else {
                    return Err(GraphError::TypeError("expected label String".to_owned()));
                };
                ctx.store_mut().add_node_label(node_id, label.to_owned())?;
                ctx.stats_mut().labels_added += 1;
                Ok(vec![vec![ProcedureValue::Node(node_id)]])
            },
        ))?;

        // Void write procedure propagating upstream rows 1:1 when chained.
        registry.register_procedure(FnProcedure::new(
            "elc.audit.touch",
            ProcedureMode::Write,
            ProcedureOutput::Void,
            |ctx: &mut ProcedureContext<'_>, args: &[ArgRef<'_>]| {
                let Some(node_id) = args.first().and_then(ArgRef::as_node_id) else {
                    return Err(GraphError::TypeError("expected Node".to_owned()));
                };
                let prop_key = args.get(1).and_then(ArgRef::as_str).unwrap_or("touched");
                ctx.store_mut().set_node_property(
                    node_id,
                    prop_key.to_owned(),
                    PropertyValue::Bool(true),
                )?;
                ctx.stats_mut().properties_set += 1;
                Ok(Vec::new())
            },
        ))?;

        // Nested Cypher read-only procedure & mutating failure guard.
        struct NestedCountProc;
        impl CypherProcedure for NestedCountProc {
            fn name(&self) -> &str {
                "elc.test.nestedReadCount"
            }

            fn output(&self) -> ProcedureOutput {
                ProcedureOutput::Columns(&["cnt"])
            }

            fn call(
                &self,
                ctx: &mut ProcedureContext<'_>,
                args: &[ArgRef<'_>],
            ) -> graph_core::Result<Vec<Vec<ProcedureValue>>> {
                let Some(cypher) = args.first().and_then(ArgRef::as_str) else {
                    return Err(GraphError::TypeError("expected Cypher String".to_owned()));
                };
                let res = ctx.execute_cypher_readonly(cypher, &QueryParams::new())?;
                let cnt = res
                    .rows
                    .first()
                    .and_then(|r| r.first())
                    .cloned()
                    .unwrap_or_else(|| EvalValue::from(0_i64));
                Ok(vec![vec![ProcedureValue::Eval(cnt)]])
            }
        }
        registry.register_procedure(NestedCountProc)?;

        // Procedure that partially mutates and fails based on flag (for WAL rollback verification).
        struct FailAfterWriteProc;
        impl CypherProcedure for FailAfterWriteProc {
            fn name(&self) -> &str {
                "elc.test.failAfterWrite"
            }

            fn mode(&self) -> ProcedureMode {
                ProcedureMode::Write
            }

            fn output(&self) -> ProcedureOutput {
                ProcedureOutput::Void
            }

            fn call(
                &self,
                ctx: &mut ProcedureContext<'_>,
                args: &[ArgRef<'_>],
            ) -> graph_core::Result<Vec<Vec<ProcedureValue>>> {
                let label = args.first().and_then(ArgRef::as_str).unwrap_or("Leaky");
                let mut params = QueryParams::new();
                params.insert("lbl", EvalValue::from(label));
                let _ = ctx.execute_cypher("CREATE (:Leaky {tag: $lbl})", &params)?;
                Err(GraphError::Execution("simulated batch error".to_owned()))
            }
        }
        registry.register_procedure(FailAfterWriteProc)?;

        Ok(())
    }
}

#[test]
fn plugin_sdk_custom_functions_procedures_void_and_nested_cypher() {
    let engine = ok(QueryEngine::new().with_plugin(ElcDemoPlugin));
    let mut store = InMemoryGraphStore::new_in_memory();

    ok(engine.execute(
        &mut store,
        "CREATE (:Switch {mRID: 'sw-1', valid_from: 100, valid_to: 200}), \
                (:Switch {mRID: 'sw-2', valid_from: 300, valid_to: 400})",
    ));

    // Zero-clone CypherFunction reading NodeId directly + regex cache + case-insensitive lookup.
    let res = ok(engine.execute(
        &mut store,
        "MATCH (n:Switch) \
         WHERE elc.entity.isActiveAtTime(n, 150) \
         RETURN n.mRID, \
                com.siemens.gemini.procedure.generateUUIDFromAttributes('Switch', n.mRID) AS uid, \
                elc.test.regexMatch(n.mRID, '^sw-\\\\d+$') AS ok",
    ));
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], EvalValue::from("sw-1"));
    assert_eq!(res.rows[0][2], EvalValue::from(true));

    // Write procedure yielding node & stats.
    let tag_res = ok(engine.execute(
        &mut store,
        "MATCH (n:Switch {mRID: 'sw-1'}) \
         CALL elc.tag.markLabel(n, 'Energized') YIELD node \
         RETURN labels(node)",
    ));
    assert_eq!(tag_res.stats.labels_added, 1);
    let lbls = match &tag_res.rows[0][0] {
        EvalValue::Scalar(PropertyValue::List(items)) => items.clone(),
        other => panic!("expected label list, got {other:?}"),
    };
    assert!(lbls.contains(&PropertyValue::String("Energized".to_owned())));

    // Void write procedure chained after MATCH AND inside CALL { WITH ... }.
    let void_chained = ok(engine.execute(
        &mut store,
        "MATCH (n:Switch) \
         CALL elc.audit.touch(n, 'seen') \
         CALL { WITH n CALL elc.audit.touch(n, 'subseen') } \
         RETURN count(n)",
    ));
    assert_eq!(void_chained.rows, vec![vec![EvalValue::from(2_i64)]]);
    assert_eq!(void_chained.stats.properties_set, 4);

    // Nested Cypher read-only succeeds; nested Cypher write inside read-only fails.
    let nested_ro = ok(engine.execute(
        &mut store,
        "CALL elc.test.nestedReadCount('MATCH (n:Switch) RETURN count(n) AS c') YIELD cnt RETURN cnt",
    ));
    assert_eq!(nested_ro.rows, vec![vec![EvalValue::from(2_i64)]]);
    assert!(engine
        .execute(
            &mut store,
            "CALL elc.test.nestedReadCount('CREATE (:Forbidden)') YIELD cnt RETURN cnt",
        )
        .is_err());

    // Write procedure rejected inside EXISTS { ... } read-only subplan.
    assert!(engine
        .execute(
            &mut store,
            "MATCH (n:Switch) WHERE EXISTS { CALL elc.tag.markLabel(n, 'Bad') YIELD node RETURN node } RETURN n",
        )
        .is_err());

    // Duplicate registration rejected cleanly.
    let mut reg = ProcedureRegistry::with_builtins();
    ok(reg.register_plugin(ElcDemoPlugin));
    assert!(matches!(
        reg.register_plugin(ElcDemoPlugin),
        Err(GraphError::InvalidArgument(_))
    ));
}

#[test]
fn write_procedure_error_rolls_back_implicit_wal_transaction() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("proc_rollback.wal");
    let mut store = ok(InMemoryGraphStore::open(StorageConfig::persistent(
        &wal_path,
        SyncMode::Fsync,
    )));
    let engine = ok(QueryEngine::new().with_plugin(ElcDemoPlugin));

    let err = engine.execute(&mut store, "CALL elc.test.failAfterWrite('nope')");
    assert!(err.is_err());

    let check = ok(engine.execute(&mut store, "MATCH (n:Leaky) RETURN count(n)"));
    assert_eq!(check.rows, vec![vec![EvalValue::from(0_i64)]]);
}
