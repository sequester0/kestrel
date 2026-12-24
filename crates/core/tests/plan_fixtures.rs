use kestrel_core::plan::{
    DetailKind, ExplainMode, NodeId, NodeKind, Severity, WarningKind, analyze_plan,
    parse_mssql_showplan, parse_postgres_plan, pretty_raw,
};

const PG_ACTUAL: &str = include_str!("fixtures/plans/postgres_actual.json");
const PG_ESTIMATED: &str = include_str!("fixtures/plans/postgres_estimated.json");
const MSSQL_ACTUAL: &str = include_str!("fixtures/plans/mssql_actual.xml");
const MSSQL_ESTIMATED_MULTI: &str = include_str!("fixtures/plans/mssql_estimated_multi.xml");

#[test]
fn postgres_actual_fixture_produces_spills_warnings_and_bottleneck() {
    let plan = parse_postgres_plan(PG_ACTUAL).unwrap();
    assert_eq!(plan.mode, ExplainMode::Actual);
    assert_eq!(plan.raw_plan, PG_ACTUAL);
    assert_eq!(plan.execution_ms, Some(15.0));
    assert_eq!(plan.planning_ms, Some(0.5));
    assert_eq!(plan.roots, vec![NodeId(0)]);
    for (index, node) in plan.nodes.iter().enumerate() {
        assert_eq!(node.id, NodeId(index as u32));
        if let Some(parent) = node.parent {
            assert!(plan.nodes[parent.0 as usize].children.contains(&node.id));
        }
    }

    let sort = plan
        .nodes
        .iter()
        .find(|node| node.operator == "Sort")
        .unwrap();
    assert!(
        sort.warnings
            .iter()
            .any(|warning| warning.kind == WarningKind::Spill)
    );
    let seq = plan
        .nodes
        .iter()
        .find(|node| node.operator == "Seq Scan" && node.relation.as_deref() == Some("events"))
        .unwrap();
    assert!(seq.warnings.iter().any(|warning| {
        warning.kind == WarningKind::RowMisestimate && warning.severity == Severity::Critical
    }));
    assert!(
        plan.warnings
            .iter()
            .any(|warning| warning.kind == WarningKind::Jit)
    );
    assert!(
        plan.bottlenecks
            .iter()
            .any(|bottleneck| bottleneck.node_id == seq.id)
    );
    assert!(
        plan.nodes
            .iter()
            .all(|node| node.kind == NodeKind::Operator)
    );

    let pretty = pretty_raw(&plan);
    assert!(pretty.contains('\n'));
    assert_eq!(plan.raw_plan, PG_ACTUAL);
}

#[test]
fn postgres_estimated_fixture_uses_cost_percentages_and_details() {
    let plan = parse_postgres_plan(PG_ESTIMATED).unwrap();
    assert_eq!(plan.mode, ExplainMode::Estimated);
    assert_eq!(plan.total_cost, Some(200.0));
    let join = plan
        .nodes
        .iter()
        .find(|node| node.operator == "Hash Join")
        .unwrap();
    assert!(
        join.details
            .iter()
            .any(|detail| detail.kind == DetailKind::JoinCond)
    );
    let sum: f32 = plan
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Operator)
        .map(|node| node.cost.pct)
        .sum();
    assert!((sum - 100.0).abs() < 0.01);

    let mut cloned = plan.clone();
    analyze_plan(&mut cloned);
    assert_eq!(cloned.nodes, plan.nodes);
    assert_eq!(cloned.bottlenecks, plan.bottlenecks);
}

#[test]
fn mssql_actual_fixture_covers_all_warning_kinds_and_key_lookups() {
    let plan = parse_mssql_showplan(MSSQL_ACTUAL).unwrap();
    assert_eq!(plan.mode, ExplainMode::Actual);
    assert_eq!(plan.dialect, kestrel_core::Dialect::TSql);
    assert_eq!(plan.raw_plan, MSSQL_ACTUAL);
    assert_eq!(plan.roots.len(), 1);

    let statement = &plan.nodes[0];
    assert_eq!(statement.kind, NodeKind::Statement);
    assert_eq!(statement.cost.total, Some(42.75));
    for kind in [
        WarningKind::NoJoinPredicate,
        WarningKind::MissingStatistics,
        WarningKind::ImplicitConversion,
        WarningKind::Spill,
    ] {
        assert!(
            statement
                .warnings
                .iter()
                .any(|warning| warning.kind == kind),
            "statement should carry {kind:?} warning"
        );
    }
    assert!(statement.warnings.iter().any(|warning| {
        warning.kind == WarningKind::ImplicitConversion && warning.severity == Severity::Critical
    }));
    assert!(statement.warnings.iter().any(|warning| {
        warning.kind == WarningKind::ImplicitConversion && warning.severity == Severity::Warning
    }));
    assert!(
        plan.warnings
            .iter()
            .any(|warning| warning.kind == WarningKind::MemoryGrant)
    );

    let key_lookup = plan
        .nodes
        .iter()
        .find(|node| node.operator == "Key Lookup")
        .unwrap();
    assert_eq!(key_lookup.relation.as_deref(), Some("Orders]Archive"));
    assert_eq!(key_lookup.schema.as_deref(), Some("dbo"));
    assert_eq!(key_lookup.alias.as_deref(), Some("o"));
    assert_eq!(key_lookup.time.as_ref().unwrap().total_ms, 8.0);
    assert_eq!(key_lookup.rows.actual_total, Some(1000.0));
    assert!(
        key_lookup
            .details
            .iter()
            .any(|detail| detail.kind == DetailKind::Filter)
    );

    let rid_lookup = plan
        .nodes
        .iter()
        .find(|node| node.operator == "RID Lookup")
        .unwrap();
    assert_eq!(rid_lookup.rows.loops, Some(500.0));
    assert!(
        rid_lookup
            .warnings
            .iter()
            .any(|warning| warning.kind == WarningKind::KeyLookup)
    );
    assert_eq!(rid_lookup.time.as_ref().unwrap().exclusive_ms, 11.0);

    let hash_match = plan
        .nodes
        .iter()
        .find(|node| node.operator == "Hash Match")
        .unwrap();
    assert_eq!(hash_match.time.as_ref().unwrap().total_ms, 19.0);
    assert_eq!(hash_match.time.as_ref().unwrap().exclusive_ms, 0.0);
    assert_eq!(hash_match.children.len(), 2);
    assert!(
        hash_match
            .details
            .iter()
            .all(|detail| detail.kind == DetailKind::Output)
    );

    assert_eq!(plan.missing_indexes.len(), 1);
    let index = &plan.missing_indexes[0];
    assert_eq!(index.table, "Orders]Archive");
    assert_eq!(index.equality, vec!["CustomerID"]);
    assert_eq!(index.inequality, vec!["OrderDate"]);
    assert_eq!(index.include, vec!["Status", "Total"]);
    assert!(index.create_sql.contains("ON [dbo].[Orders]]Archive]"));
    assert!(index.create_sql.contains("([CustomerID], [OrderDate])"));
    assert!(index.create_sql.contains("INCLUDE ([Status], [Total])"));

    assert!(
        plan.bottlenecks
            .iter()
            .all(|bottleneck| plan.nodes[bottleneck.node_id.0 as usize].kind == NodeKind::Operator)
    );
    assert!(pretty_raw(&plan).contains('\n'));
}

#[test]
fn mssql_estimated_multi_fixture_parses_plan_and_ignores_planless_statement() {
    let plan = parse_mssql_showplan(MSSQL_ESTIMATED_MULTI).unwrap();
    assert_eq!(plan.mode, ExplainMode::Estimated);
    assert_eq!(plan.roots.len(), 2);
    assert_eq!(plan.total_cost, Some(1.75));
    let operator = plan
        .nodes
        .iter()
        .find(|node| node.operator == "Index Scan")
        .unwrap();
    assert_eq!(operator.relation.as_deref(), Some("Orders"));
    assert_eq!(operator.index.as_deref(), Some("IX_Orders_Customer"));
    assert_eq!(operator.parent, Some(NodeId(0)));
    let constant_scan = plan
        .nodes
        .iter()
        .find(|node| node.operator == "Constant Scan")
        .unwrap();
    assert_eq!(constant_scan.parent, plan.roots.get(1).copied());
    assert!(
        operator
            .details
            .iter()
            .any(|detail| detail.kind == DetailKind::Filter)
    );
}
