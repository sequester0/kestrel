//! Demo PostgreSQL dataset and provider factory.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kestrel_core::{
    AdminObject, AdminObjectKind, AdminObjectList, AuthMethod, CellValue, ColumnMeta,
    ConnectionProfile, ConnectionProvider, CoreError, CoreResult, DiagramColumn, DiagramRelation,
    DiagramSchema, DiagramScope, DiagramTable, Dialect, Environment, ExecutionPlan,
    ExistingPrivilege, ExplainMode, ExplainRequest, ForeignKey, GrantTarget, ObjectColumn,
    ObjectDetails, ObjectIndex, Privilege, ProviderFactory, QueryRequest, RoleAttributes,
    RoleChange, RoleDetails, RoleGrants, RoleInfo, RoutineKind, RoutineRef, SecretKey, SecretStore,
    SequenceRef, ServiceKind, SqlAdminProvider, SqlProvider, TableId, TableRef, TablespaceInfo,
    TabularResult, TriggerInfo, ensure_explainable, ensure_writable, normalize_valid_until,
    parse_object_name, parse_postgres_plan, validate_role_change,
};
use uuid::Uuid;

/// Sample statement run by the visual verification mode.
pub const DEMO_QUERY: &str = r#"SELECT * FROM "public"."characters" LIMIT 100"#;

const DEMO_SCHEMA: &str = "public";

#[derive(Debug, Clone, Copy)]
struct DemoColumnDef {
    name: &'static str,
    sql_type: &'static str,
    nullable: bool,
    default: Option<&'static str>,
    identity: bool,
    is_pk: bool,
}

impl DemoColumnDef {
    const fn new(name: &'static str, sql_type: &'static str) -> Self {
        Self {
            name,
            sql_type,
            nullable: false,
            default: None,
            identity: false,
            is_pk: false,
        }
    }

    const fn nullable(mut self) -> Self {
        self.nullable = true;
        self
    }

    const fn default(mut self, expression: &'static str) -> Self {
        self.default = Some(expression);
        self
    }

    const fn identity(mut self) -> Self {
        self.identity = true;
        self
    }

    const fn primary(mut self) -> Self {
        self.is_pk = true;
        self
    }
}

#[derive(Debug, Clone, Copy)]
struct DemoIndexDef {
    name: &'static str,
    unique: bool,
    primary: bool,
    columns: &'static [&'static str],
    included: &'static [&'static str],
}

const fn primary_index(name: &'static str, columns: &'static [&'static str]) -> DemoIndexDef {
    DemoIndexDef {
        name,
        unique: true,
        primary: true,
        columns,
        included: &[],
    }
}

const fn unique_index(name: &'static str, columns: &'static [&'static str]) -> DemoIndexDef {
    DemoIndexDef {
        name,
        unique: true,
        primary: false,
        columns,
        included: &[],
    }
}

const fn index(name: &'static str, columns: &'static [&'static str]) -> DemoIndexDef {
    DemoIndexDef {
        name,
        unique: false,
        primary: false,
        columns,
        included: &[],
    }
}

const fn include_index(
    name: &'static str,
    columns: &'static [&'static str],
    included: &'static [&'static str],
) -> DemoIndexDef {
    DemoIndexDef {
        name,
        unique: false,
        primary: false,
        columns,
        included,
    }
}

#[derive(Debug, Clone, Copy)]
struct DemoForeignKeyDef {
    name: &'static str,
    table: &'static str,
    columns: &'static [&'static str],
    ref_table: &'static str,
    ref_columns: &'static [&'static str],
}

const fn foreign_key(
    name: &'static str,
    table: &'static str,
    columns: &'static [&'static str],
    ref_table: &'static str,
    ref_columns: &'static [&'static str],
) -> DemoForeignKeyDef {
    DemoForeignKeyDef {
        name,
        table,
        columns,
        ref_table,
        ref_columns,
    }
}

#[derive(Debug, Clone, Copy)]
struct DemoTableDef {
    name: &'static str,
    row_estimate: u64,
    columns: &'static [DemoColumnDef],
    indexes: &'static [DemoIndexDef],
    foreign_keys: &'static [DemoForeignKeyDef],
}

const ORGANIZATIONS_COLUMNS: &[DemoColumnDef] = &[
    DemoColumnDef::new("id", "bigint").primary().identity(),
    DemoColumnDef::new("name", "text"),
    DemoColumnDef::new("slug", "text"),
    DemoColumnDef::new("plan", "text").default("'free'::text"),
    DemoColumnDef::new("created_at", "timestamp with time zone").default("now()"),
];
const ORGANIZATIONS_INDEXES: &[DemoIndexDef] = &[
    primary_index("organizations_pkey", &["id"]),
    unique_index("organizations_slug_key", &["slug"]),
];

const ROLES_COLUMNS: &[DemoColumnDef] = &[
    DemoColumnDef::new("id", "bigint").primary().identity(),
    DemoColumnDef::new("code", "text"),
    DemoColumnDef::new("description", "text").nullable(),
];
const ROLES_INDEXES: &[DemoIndexDef] = &[
    primary_index("roles_pkey", &["id"]),
    unique_index("roles_code_key", &["code"]),
];

const USERS_COLUMNS: &[DemoColumnDef] = &[
    DemoColumnDef::new("id", "bigint").primary().identity(),
    DemoColumnDef::new("organization_id", "bigint"),
    DemoColumnDef::new("email", "text"),
    DemoColumnDef::new("display_name", "text"),
    DemoColumnDef::new("status", "text").default("'active'::text"),
    DemoColumnDef::new("created_at", "timestamp with time zone").default("now()"),
];
const USERS_INDEXES: &[DemoIndexDef] = &[
    primary_index("users_pkey", &["id"]),
    unique_index("users_email_key", &["email"]),
    index("idx_users_org_status", &["organization_id", "status"]),
    include_index("idx_users_org_email", &["organization_id"], &["email"]),
];
const USERS_FOREIGN_KEYS: &[DemoForeignKeyDef] = &[foreign_key(
    "fk_users_organization",
    "users",
    &["organization_id"],
    "organizations",
    &["id"],
)];

const USER_ROLES_COLUMNS: &[DemoColumnDef] = &[
    DemoColumnDef::new("user_id", "bigint").primary(),
    DemoColumnDef::new("role_id", "bigint").primary(),
    DemoColumnDef::new("assigned_at", "timestamp with time zone").default("now()"),
];
const USER_ROLES_INDEXES: &[DemoIndexDef] = &[
    primary_index("user_roles_pkey", &["user_id", "role_id"]),
    index("idx_user_roles_role", &["role_id"]),
];
const USER_ROLES_FOREIGN_KEYS: &[DemoForeignKeyDef] = &[
    foreign_key(
        "fk_user_roles_user",
        "user_roles",
        &["user_id"],
        "users",
        &["id"],
    ),
    foreign_key(
        "fk_user_roles_role",
        "user_roles",
        &["role_id"],
        "roles",
        &["id"],
    ),
];

const PROJECTS_COLUMNS: &[DemoColumnDef] = &[
    DemoColumnDef::new("id", "bigint").primary().identity(),
    DemoColumnDef::new("organization_id", "bigint"),
    DemoColumnDef::new("owner_id", "bigint"),
    DemoColumnDef::new("name", "text"),
    DemoColumnDef::new("status", "text").default("'active'::text"),
    DemoColumnDef::new("budget", "numeric(12,2)").default("0"),
    DemoColumnDef::new("created_at", "timestamp with time zone").default("now()"),
];
const PROJECTS_INDEXES: &[DemoIndexDef] = &[
    primary_index("projects_pkey", &["id"]),
    unique_index("uq_projects_org_id", &["organization_id", "id"]),
    unique_index("uq_projects_org_name", &["organization_id", "name"]),
    index("idx_projects_owner", &["owner_id"]),
];
const PROJECTS_FOREIGN_KEYS: &[DemoForeignKeyDef] = &[
    foreign_key(
        "fk_projects_organization",
        "projects",
        &["organization_id"],
        "organizations",
        &["id"],
    ),
    foreign_key(
        "fk_projects_owner",
        "projects",
        &["owner_id"],
        "users",
        &["id"],
    ),
];

const ORDERS_COLUMNS: &[DemoColumnDef] = &[
    DemoColumnDef::new("id", "bigint").primary().identity(),
    DemoColumnDef::new("organization_id", "bigint"),
    DemoColumnDef::new("project_id", "bigint"),
    DemoColumnDef::new("order_no", "text"),
    DemoColumnDef::new("status", "text").default("'pending'::text"),
    DemoColumnDef::new("total", "numeric(14,2)").default("0"),
    DemoColumnDef::new("placed_at", "timestamp with time zone").default("now()"),
];
const ORDERS_INDEXES: &[DemoIndexDef] = &[
    primary_index("orders_pkey", &["id"]),
    unique_index("uq_orders_org_id", &["organization_id", "id"]),
    unique_index("uq_orders_org_no", &["organization_id", "order_no"]),
    index("idx_orders_org_project", &["organization_id", "project_id"]),
];
const ORDERS_FOREIGN_KEYS: &[DemoForeignKeyDef] = &[
    foreign_key(
        "fk_orders_organization",
        "orders",
        &["organization_id"],
        "organizations",
        &["id"],
    ),
    foreign_key(
        "fk_orders_project",
        "orders",
        &["organization_id", "project_id"],
        "projects",
        &["organization_id", "id"],
    ),
];

const ORDER_ITEMS_COLUMNS: &[DemoColumnDef] = &[
    DemoColumnDef::new("order_id", "bigint").primary(),
    DemoColumnDef::new("line_no", "integer").primary(),
    DemoColumnDef::new("organization_id", "bigint"),
    DemoColumnDef::new("product_sku", "text"),
    DemoColumnDef::new("quantity", "integer").default("1"),
    DemoColumnDef::new("unit_price", "numeric(12,2)"),
];
const ORDER_ITEMS_INDEXES: &[DemoIndexDef] = &[
    primary_index("order_items_pkey", &["order_id", "line_no"]),
    index("idx_order_items_sku", &["product_sku"]),
];
const ORDER_ITEMS_FOREIGN_KEYS: &[DemoForeignKeyDef] = &[foreign_key(
    "fk_order_items_order",
    "order_items",
    &["organization_id", "order_id"],
    "orders",
    &["organization_id", "id"],
)];

const AUDIT_LOGS_COLUMNS: &[DemoColumnDef] = &[
    DemoColumnDef::new("id", "bigint").primary().identity(),
    DemoColumnDef::new("organization_id", "bigint"),
    DemoColumnDef::new("actor_user_id", "bigint").nullable(),
    DemoColumnDef::new("entity_type", "text"),
    DemoColumnDef::new("entity_id", "bigint").nullable(),
    DemoColumnDef::new("action", "text"),
    DemoColumnDef::new("occurred_at", "timestamp with time zone").default("now()"),
];
const AUDIT_LOGS_INDEXES: &[DemoIndexDef] = &[
    primary_index("audit_logs_pkey", &["id"]),
    index(
        "idx_audit_logs_org_time",
        &["organization_id", "occurred_at"],
    ),
    index("idx_audit_logs_actor", &["actor_user_id"]),
];
const AUDIT_LOGS_FOREIGN_KEYS: &[DemoForeignKeyDef] = &[
    foreign_key(
        "fk_audit_logs_organization",
        "audit_logs",
        &["organization_id"],
        "organizations",
        &["id"],
    ),
    foreign_key(
        "fk_audit_logs_actor",
        "audit_logs",
        &["actor_user_id"],
        "users",
        &["id"],
    ),
];

const DEMO_SCHEMA_TABLES: &[DemoTableDef] = &[
    DemoTableDef {
        name: "organizations",
        row_estimate: 42,
        columns: ORGANIZATIONS_COLUMNS,
        indexes: ORGANIZATIONS_INDEXES,
        foreign_keys: &[],
    },
    DemoTableDef {
        name: "roles",
        row_estimate: 6,
        columns: ROLES_COLUMNS,
        indexes: ROLES_INDEXES,
        foreign_keys: &[],
    },
    DemoTableDef {
        name: "users",
        row_estimate: 1_250,
        columns: USERS_COLUMNS,
        indexes: USERS_INDEXES,
        foreign_keys: USERS_FOREIGN_KEYS,
    },
    DemoTableDef {
        name: "user_roles",
        row_estimate: 2_860,
        columns: USER_ROLES_COLUMNS,
        indexes: USER_ROLES_INDEXES,
        foreign_keys: USER_ROLES_FOREIGN_KEYS,
    },
    DemoTableDef {
        name: "projects",
        row_estimate: 320,
        columns: PROJECTS_COLUMNS,
        indexes: PROJECTS_INDEXES,
        foreign_keys: PROJECTS_FOREIGN_KEYS,
    },
    DemoTableDef {
        name: "orders",
        row_estimate: 18_400,
        columns: ORDERS_COLUMNS,
        indexes: ORDERS_INDEXES,
        foreign_keys: ORDERS_FOREIGN_KEYS,
    },
    DemoTableDef {
        name: "order_items",
        row_estimate: 94_200,
        columns: ORDER_ITEMS_COLUMNS,
        indexes: ORDER_ITEMS_INDEXES,
        foreign_keys: ORDER_ITEMS_FOREIGN_KEYS,
    },
    DemoTableDef {
        name: "audit_logs",
        row_estimate: 512_000,
        columns: AUDIT_LOGS_COLUMNS,
        indexes: AUDIT_LOGS_INDEXES,
        foreign_keys: AUDIT_LOGS_FOREIGN_KEYS,
    },
];

const DEMO_ROUTINE_ORDER_TOTAL: &str = r#"CREATE OR REPLACE FUNCTION public.order_total(p_order_id bigint)
RETURNS numeric(14,2)
LANGUAGE sql
STABLE
AS $$
    SELECT COALESCE(SUM(quantity * unit_price), 0)::numeric(14,2)
    FROM public.order_items
    WHERE order_id = p_order_id;
$$;"#;

const DEMO_ROUTINE_USER_DISPLAY_LABEL: &str = r#"CREATE OR REPLACE FUNCTION public.user_display_label(p_user_id bigint)
RETURNS text
LANGUAGE sql
STABLE
AS $$
    SELECT COALESCE(NULLIF(display_name, ''), email)
    FROM public.users
    WHERE id = p_user_id;
$$;"#;

const DEMO_ROUTINE_ARCHIVE_AUDIT_LOGS: &str = r#"CREATE OR REPLACE PROCEDURE public.archive_audit_logs(p_before timestamp with time zone)
LANGUAGE plpgsql
AS $$
BEGIN
    DELETE FROM public.audit_logs
    WHERE occurred_at < p_before;
END;
$$;"#;

struct DemoRoutineDef {
    name: &'static str,
    kind: RoutineKind,
    arguments: &'static str,
    return_type: Option<&'static str>,
    definition: &'static str,
}

const DEMO_ROUTINES: &[DemoRoutineDef] = &[
    DemoRoutineDef {
        name: "order_total",
        kind: RoutineKind::Function,
        arguments: "p_order_id bigint",
        return_type: Some("numeric(14,2)"),
        definition: DEMO_ROUTINE_ORDER_TOTAL,
    },
    DemoRoutineDef {
        name: "user_display_label",
        kind: RoutineKind::Function,
        arguments: "p_user_id bigint",
        return_type: Some("text"),
        definition: DEMO_ROUTINE_USER_DISPLAY_LABEL,
    },
    DemoRoutineDef {
        name: "archive_audit_logs",
        kind: RoutineKind::Procedure,
        arguments: "p_before timestamp with time zone",
        return_type: None,
        definition: DEMO_ROUTINE_ARCHIVE_AUDIT_LOGS,
    },
];

struct DemoSequenceDef {
    name: &'static str,
    data_type: &'static str,
    start_value: &'static str,
    increment: &'static str,
}

const DEMO_SEQUENCES: &[DemoSequenceDef] = &[
    DemoSequenceDef {
        name: "order_number_seq",
        data_type: "bigint",
        start_value: "1000",
        increment: "1",
    },
    DemoSequenceDef {
        name: "audit_log_id_seq",
        data_type: "bigint",
        start_value: "1",
        increment: "1",
    },
];

fn demo_table_by_name(name: &str) -> Option<&'static DemoTableDef> {
    DEMO_SCHEMA_TABLES.iter().find(|table| table.name == name)
}

fn demo_triggers(table_name: &str) -> Vec<TriggerInfo> {
    match table_name {
        "orders" => vec![TriggerInfo {
            name: "trg_orders_set_placed_at".to_string(),
            timing: "BEFORE".to_string(),
            events: vec!["INSERT".to_string()],
            enabled: true,
        }],
        "users" => vec![TriggerInfo {
            name: "trg_users_touch_audit".to_string(),
            timing: "AFTER".to_string(),
            events: vec!["INSERT".to_string(), "UPDATE".to_string()],
            enabled: true,
        }],
        _ => Vec::new(),
    }
}

fn demo_foreign_key(def: &DemoForeignKeyDef) -> ForeignKey {
    ForeignKey {
        name: def.name.to_string(),
        schema: DEMO_SCHEMA.to_string(),
        table: def.table.to_string(),
        columns: def
            .columns
            .iter()
            .map(|column| (*column).to_string())
            .collect(),
        ref_schema: DEMO_SCHEMA.to_string(),
        ref_table: def.ref_table.to_string(),
        ref_columns: def
            .ref_columns
            .iter()
            .map(|column| (*column).to_string())
            .collect(),
    }
}

fn demo_object_details(def: &DemoTableDef) -> ObjectDetails {
    let columns = def
        .columns
        .iter()
        .map(|column| ObjectColumn {
            name: column.name.to_string(),
            sql_type: column.sql_type.to_string(),
            nullable: column.nullable,
            default: column.default.map(str::to_string),
            identity: column.identity,
            is_pk: column.is_pk,
        })
        .collect();
    let indexes = def
        .indexes
        .iter()
        .map(|index| ObjectIndex {
            name: index.name.to_string(),
            unique: index.unique,
            primary: index.primary,
            columns: index
                .columns
                .iter()
                .map(|column| (*column).to_string())
                .collect(),
            included: index
                .included
                .iter()
                .map(|column| (*column).to_string())
                .collect(),
        })
        .collect();
    let foreign_keys = def.foreign_keys.iter().map(demo_foreign_key).collect();
    let referenced_by = DEMO_SCHEMA_TABLES
        .iter()
        .flat_map(|table| table.foreign_keys.iter())
        .filter(|foreign_key| foreign_key.ref_table == def.name)
        .map(demo_foreign_key)
        .collect();
    ObjectDetails {
        schema: DEMO_SCHEMA.to_string(),
        name: def.name.to_string(),
        kind: "table".to_string(),
        columns,
        indexes,
        foreign_keys,
        referenced_by,
        row_estimate: Some(def.row_estimate),
        triggers: demo_triggers(def.name),
    }
}

fn demo_diagram_for_tables(selected: &[&DemoTableDef]) -> DiagramSchema {
    let selected_names: HashSet<&str> = selected.iter().map(|table| table.name).collect();
    let tables = selected
        .iter()
        .map(|def| DiagramTable {
            id: TableId {
                schema: DEMO_SCHEMA.to_string(),
                name: def.name.to_string(),
            },
            columns: def
                .columns
                .iter()
                .map(|column| DiagramColumn {
                    name: column.name.to_string(),
                    sql_type: column.sql_type.to_string(),
                    is_pk: column.is_pk,
                    is_fk: def
                        .foreign_keys
                        .iter()
                        .any(|foreign_key| foreign_key.columns.contains(&column.name)),
                    nullable: column.nullable,
                })
                .collect(),
        })
        .collect();

    let mut relations = Vec::new();
    for table in selected {
        for foreign_key in table.foreign_keys {
            if !selected_names.contains(foreign_key.ref_table) {
                continue;
            }
            relations.push(DiagramRelation {
                name: foreign_key.name.to_string(),
                from_table: TableId {
                    schema: DEMO_SCHEMA.to_string(),
                    name: table.name.to_string(),
                },
                from_columns: foreign_key
                    .columns
                    .iter()
                    .map(|column| (*column).to_string())
                    .collect(),
                to_table: TableId {
                    schema: DEMO_SCHEMA.to_string(),
                    name: foreign_key.ref_table.to_string(),
                },
                to_columns: foreign_key
                    .ref_columns
                    .iter()
                    .map(|column| (*column).to_string())
                    .collect(),
            });
        }
    }

    DiagramSchema {
        tables,
        relations,
        truncated: false,
    }
}

fn demo_table_scope(table_id: &TableId) -> Option<Vec<&'static DemoTableDef>> {
    let schema = if table_id.schema.is_empty() {
        DEMO_SCHEMA
    } else {
        table_id.schema.as_str()
    };
    if schema != DEMO_SCHEMA {
        return None;
    }
    let focus = demo_table_by_name(&table_id.name)?;
    let mut selected_names: HashSet<&str> = HashSet::new();
    selected_names.insert(focus.name);
    for table in DEMO_SCHEMA_TABLES {
        for foreign_key in table.foreign_keys {
            if table.name == focus.name {
                selected_names.insert(foreign_key.ref_table);
            }
            if foreign_key.ref_table == focus.name {
                selected_names.insert(table.name);
            }
        }
    }

    let mut selected = vec![focus];
    for table in DEMO_SCHEMA_TABLES {
        if table.name != focus.name && selected_names.contains(table.name) {
            selected.push(table);
        }
    }
    Some(selected)
}

fn legacy_object_details(name: &str) -> Option<ObjectDetails> {
    if !matches!(
        name,
        "characters" | "vehicles" | "player_accounts" | "item_definitions"
    ) {
        return None;
    }
    let result = demo_result_for(name);
    let columns = result
        .columns
        .iter()
        .map(|column| ObjectColumn {
            name: column.name.clone(),
            sql_type: column.type_name.clone().unwrap_or_default(),
            nullable: column.nullable.unwrap_or(true),
            default: None,
            identity: column.name == "id",
            is_pk: column.name == "id",
        })
        .collect();
    Some(ObjectDetails {
        schema: DEMO_SCHEMA.to_string(),
        name: name.to_string(),
        kind: "table".to_string(),
        columns,
        indexes: vec![ObjectIndex {
            name: format!("{name}_pkey"),
            unique: true,
            primary: true,
            columns: vec!["id".to_string()],
            included: Vec::new(),
        }],
        foreign_keys: Vec::new(),
        referenced_by: Vec::new(),
        row_estimate: Some(result.rows.len() as u64),
        triggers: Vec::new(),
    })
}

fn legacy_diagram_for_table(details: &ObjectDetails) -> DiagramSchema {
    DiagramSchema {
        tables: vec![DiagramTable {
            id: TableId {
                schema: DEMO_SCHEMA.to_string(),
                name: details.name.clone(),
            },
            columns: details
                .columns
                .iter()
                .map(|column| DiagramColumn {
                    name: column.name.clone(),
                    sql_type: column.sql_type.clone(),
                    is_pk: column.is_pk,
                    is_fk: false,
                    nullable: column.nullable,
                })
                .collect(),
        }],
        relations: Vec::new(),
        truncated: false,
    }
}

fn demo_column(name: &str, type_name: &str) -> ColumnMeta {
    ColumnMeta {
        name: name.to_string(),
        type_name: Some(type_name.to_string()),
        nullable: Some(true),
    }
}

fn demo_characters() -> TabularResult {
    const NAMES: [&str; 8] = [
        "Ayla", "Bora", "Ceren", "Deniz", "Emre", "Funda", "Gizem", "Harun",
    ];
    const CLASSES: [&str; 6] = [
        "Ranger", "Sentinel", "Warden", "Arcanist", "Tinkerer", "Vanguard",
    ];

    let rows = (0..48)
        .map(|index| {
            let i = index as usize;
            let level = 12 + (i % 38) as i64;
            let score = 9_400 + (i as i64 * 137);
            let last_login = format!(
                "2026-12-{:02} {:02}:{:02}:00+00",
                1 + (i % 12),
                i % 24,
                (i * 7) % 60
            );
            vec![
                CellValue::Int(1_001 + i as i64),
                CellValue::text(NAMES[i % NAMES.len()]),
                CellValue::text(CLASSES[i % CLASSES.len()]),
                CellValue::Int(level),
                CellValue::Int(score),
                CellValue::text(last_login),
            ]
        })
        .collect();

    TabularResult::new(
        vec![
            demo_column("id", "int8"),
            demo_column("name", "text"),
            demo_column("class", "text"),
            demo_column("level", "int4"),
            demo_column("score", "int8"),
            demo_column("last_login", "timestamptz"),
        ],
        rows,
    )
}

fn demo_audit_logs() -> TabularResult {
    let rows = (0..24)
        .map(|index| {
            let i = index as usize;
            vec![
                CellValue::Int(50_001 + i as i64),
                CellValue::text(["ayla", "bora", "service-bot"][i % 3]),
                CellValue::text(["INSERT", "UPDATE", "DELETE", "LOGIN", "EXPORT"][i % 5]),
                CellValue::text(format!("public.characters#{}", 1_001 + i)),
                CellValue::text(format!(
                    "2026-12-13 {:02}:{:02}:00+00",
                    i % 24,
                    (i * 13) % 60
                )),
            ]
        })
        .collect();

    TabularResult::new(
        vec![
            demo_column("id", "int8"),
            demo_column("actor", "text"),
            demo_column("action", "text"),
            demo_column("target", "text"),
            demo_column("occurred_at", "timestamptz"),
        ],
        rows,
    )
}

fn demo_vehicles() -> TabularResult {
    let rows = (0..18)
        .map(|index| {
            let i = index as usize;
            vec![
                CellValue::Int(700 + i as i64),
                CellValue::text(["Ayla", "Ceren", "Emre", "Gizem"][i % 4]),
                CellValue::text(["Skiff", "Hauler", "Interceptor", "Rover"][i % 4]),
                CellValue::text(["Orion", "Vega", "Cygnus", "Lyra"][i % 4]),
                CellValue::Int(60 + (i as i64 * 7) % 40),
            ]
        })
        .collect();

    TabularResult::new(
        vec![
            demo_column("id", "int8"),
            demo_column("owner", "text"),
            demo_column("model", "text"),
            demo_column("sector", "text"),
            demo_column("integrity", "int4"),
        ],
        rows,
    )
}

fn demo_player_accounts() -> TabularResult {
    let rows = (0..16)
        .map(|index| {
            let i = index as usize;
            vec![
                CellValue::Int(9_000 + i as i64),
                CellValue::text(format!("player_{:02}", i + 1)),
                CellValue::text(format!("player{}@example.test", i + 1)),
                CellValue::text(["active", "active", "suspended"][i % 3]),
                CellValue::text(format!("2026-0{}-{:02}T08:00:00Z", 1 + i % 9, 1 + i % 27)),
            ]
        })
        .collect();

    TabularResult::new(
        vec![
            demo_column("id", "int8"),
            demo_column("username", "text"),
            demo_column("email", "text"),
            demo_column("status", "text"),
            demo_column("created_at", "timestamptz"),
        ],
        rows,
    )
}

fn demo_item_definitions() -> TabularResult {
    let rows = (0..20)
        .map(|index| {
            let i = index as usize;
            vec![
                CellValue::Int(300 + i as i64),
                CellValue::text(
                    ["Medkit", "Plasma Cell", "Ore", "Data Shard", "Turret Kit"][i % 5],
                ),
                CellValue::text(["common", "rare", "epic", "legendary"][i % 4]),
                CellValue::Int(25 + (i as i64 * 11) % 900),
                CellValue::Bool(i.is_multiple_of(2)),
            ]
        })
        .collect();

    TabularResult::new(
        vec![
            demo_column("id", "int8"),
            demo_column("name", "text"),
            demo_column("rarity", "text"),
            demo_column("value", "int4"),
            demo_column("stackable", "bool"),
        ],
        rows,
    )
}

/// Fallback result for any statement that does not mention a known table.
fn demo_overview() -> TabularResult {
    TabularResult::new(
        vec![demo_column("metric", "text"), demo_column("value", "text")],
        vec![
            vec![CellValue::text("database"), CellValue::text("score_rp")],
            vec![CellValue::text("server_version"), CellValue::text("16.4")],
            vec![CellValue::text("active_connections"), CellValue::text("7")],
        ],
    )
}

fn demo_result_for(sql: &str) -> TabularResult {
    let sql = sql.to_ascii_lowercase();
    if sql.contains("audit_logs") {
        demo_audit_logs()
    } else if sql.contains("vehicles") {
        demo_vehicles()
    } else if sql.contains("player_accounts") {
        demo_player_accounts()
    } else if sql.contains("item_definitions") {
        demo_item_definitions()
    } else if sql.contains("characters") {
        demo_characters()
    } else {
        demo_overview()
    }
}

/// Canned estimated plan for the demo connection.
const DEMO_ESTIMATED_PLAN: &str = r#"[
  {
    "Plan": {
      "Node Type": "Hash Join",
      "Startup Cost": 14.5,
      "Total Cost": 312.75,
      "Plan Rows": 2400,
      "Hash Cond": "(c.id = a.character_id)",
      "Plans": [
        {
          "Node Type": "Seq Scan",
          "Parent Relationship": "Outer",
          "Relation Name": "characters",
          "Schema": "public",
          "Alias": "c",
          "Startup Cost": 0.0,
          "Total Cost": 230.0,
          "Plan Rows": 12000,
          "Filter": "(c.level >= 30)",
          "Output": ["c.id", "c.name", "c.class", "c.level", "c.score"]
        },
        {
          "Node Type": "Hash",
          "Parent Relationship": "Inner",
          "Startup Cost": 10.25,
          "Total Cost": 10.25,
          "Plan Rows": 500,
          "Plans": [
            {
              "Node Type": "Seq Scan",
              "Parent Relationship": "Outer",
              "Relation Name": "player_accounts",
              "Schema": "public",
              "Alias": "a",
              "Startup Cost": 0.0,
              "Total Cost": 10.25,
              "Plan Rows": 500,
              "Filter": "(a.status = 'active')",
              "Output": ["a.id", "a.username", "a.status"]
            }
          ]
        }
      ]
    },
    "Planning Time": 0.82
  }
]"#;

/// Canned actual plan for the demo connection, including runtime counters.
const DEMO_ACTUAL_PLAN: &str = r#"[
  {
    "Plan": {
      "Node Type": "Hash Join",
      "Startup Cost": 14.5,
      "Total Cost": 312.75,
      "Plan Rows": 8000,
      "Actual Rows": 2400,
      "Actual Loops": 1,
      "Actual Total Time": 42.5,
      "Hash Cond": "(c.id = a.character_id)",
      "Shared Hit Blocks": 1470,
      "Shared Read Blocks": 120,
      "Plans": [
        {
          "Node Type": "Seq Scan",
          "Parent Relationship": "Outer",
          "Relation Name": "characters",
          "Schema": "public",
          "Alias": "c",
          "Startup Cost": 0.0,
          "Total Cost": 230.0,
          "Plan Rows": 12000,
          "Actual Rows": 42000,
          "Actual Loops": 1,
          "Actual Total Time": 28.4,
          "Rows Removed by Filter": 38000,
          "Shared Hit Blocks": 1450,
          "Shared Read Blocks": 120,
          "Filter": "(c.level >= 30)",
          "Output": ["c.id", "c.name", "c.class", "c.level", "c.score"]
        },
        {
          "Node Type": "Hash",
          "Parent Relationship": "Inner",
          "Startup Cost": 10.25,
          "Total Cost": 10.25,
          "Plan Rows": 500,
          "Actual Rows": 500,
          "Actual Loops": 1,
          "Actual Total Time": 1.5,
          "Plans": [
            {
              "Node Type": "Seq Scan",
              "Parent Relationship": "Outer",
              "Relation Name": "player_accounts",
              "Schema": "public",
              "Alias": "a",
              "Startup Cost": 0.0,
              "Total Cost": 10.25,
              "Plan Rows": 500,
              "Actual Rows": 500,
              "Actual Loops": 1,
              "Actual Total Time": 2.1,
              "Shared Hit Blocks": 20,
              "Filter": "(a.status = 'active')",
              "Output": ["a.id", "a.username", "a.status"]
            }
          ]
        }
      ]
    },
    "Planning Time": 0.9,
    "Execution Time": 44.2
  }
]"#;

fn demo_plan_json(mode: ExplainMode) -> &'static str {
    match mode {
        ExplainMode::Estimated => DEMO_ESTIMATED_PLAN,
        ExplainMode::Actual => DEMO_ACTUAL_PLAN,
    }
}

#[derive(Debug, Clone)]
struct DemoRoleRecord {
    info: RoleInfo,
    member_of: Vec<String>,
    is_current_user: bool,
}

#[derive(Debug, Clone)]
struct DemoAdminState {
    roles: BTreeMap<String, DemoRoleRecord>,
    tablespaces: Vec<TablespaceInfo>,
    grants: BTreeMap<(String, String), RoleGrants>,
}

impl DemoAdminState {
    fn seeded(database: &str) -> Self {
        let mut roles = BTreeMap::new();
        let mut insert_role = |name: &str,
                               comment: Option<&str>,
                               attributes: RoleAttributes,
                               is_system: bool,
                               member_of: Vec<&str>,
                               is_current_user: bool| {
            roles.insert(
                name.to_string(),
                DemoRoleRecord {
                    info: RoleInfo {
                        name: name.to_string(),
                        comment: comment.map(str::to_string),
                        attributes,
                        is_system,
                    },
                    member_of: member_of.into_iter().map(str::to_string).collect(),
                    is_current_user,
                },
            );
        };

        insert_role(
            "admin",
            Some("Superuser administrator"),
            RoleAttributes {
                can_login: true,
                superuser: true,
                ..RoleAttributes::default()
            },
            false,
            Vec::new(),
            true,
        );
        insert_role(
            "app_rw",
            Some("Application read/write role"),
            RoleAttributes {
                can_login: true,
                ..RoleAttributes::default()
            },
            false,
            Vec::new(),
            false,
        );
        insert_role(
            "analyst",
            Some("Read-only analyst with expiry"),
            RoleAttributes {
                can_login: true,
                valid_until: Some("2027-06-30 00:00:00+00".to_string()),
                ..RoleAttributes::default()
            },
            false,
            vec!["readonly"],
            false,
        );
        insert_role(
            "readonly",
            Some("Read-only role"),
            RoleAttributes::default(),
            false,
            Vec::new(),
            false,
        );
        insert_role(
            "pg_read_all_data",
            Some("Built-in role granting read access to all data"),
            RoleAttributes::default(),
            true,
            Vec::new(),
            false,
        );

        let tablespaces = vec![
            TablespaceInfo {
                name: "pg_default".to_string(),
                owner: "postgres".to_string(),
                location: None,
                comment: Some("Default tablespace".to_string()),
            },
            TablespaceInfo {
                name: "pg_global".to_string(),
                owner: "postgres".to_string(),
                location: None,
                comment: Some("Shared system catalog tablespace".to_string()),
            },
            TablespaceInfo {
                name: "fast_ssd".to_string(),
                owner: "postgres".to_string(),
                location: Some("/mnt/fast_ssd".to_string()),
                comment: Some("Fast local SSD tablespace".to_string()),
            },
        ];

        let mut grants = BTreeMap::new();
        let orders = GrantTarget::Table {
            schema: DEMO_SCHEMA.to_string(),
            name: "orders".to_string(),
        };
        let order_items = GrantTarget::Table {
            schema: DEMO_SCHEMA.to_string(),
            name: "order_items".to_string(),
        };
        let users = GrantTarget::Table {
            schema: DEMO_SCHEMA.to_string(),
            name: "users".to_string(),
        };
        let organizations = GrantTarget::Table {
            schema: DEMO_SCHEMA.to_string(),
            name: "organizations".to_string(),
        };
        let projects = GrantTarget::Table {
            schema: DEMO_SCHEMA.to_string(),
            name: "projects".to_string(),
        };
        let audit_logs = GrantTarget::Table {
            schema: DEMO_SCHEMA.to_string(),
            name: "audit_logs".to_string(),
        };
        let order_sequence = GrantTarget::Sequence {
            schema: DEMO_SCHEMA.to_string(),
            name: "order_number_seq".to_string(),
        };
        let public_schema = GrantTarget::Schema(DEMO_SCHEMA.to_string());
        let database_target = GrantTarget::Database(database.to_string());

        let mut app_rw = RoleGrants::new();
        for privilege in [
            Privilege::Select,
            Privilege::Insert,
            Privilege::Update,
            Privilege::Delete,
        ] {
            add_demo_grant(&mut app_rw, orders.clone(), privilege, false, None, false);
            add_demo_grant(
                &mut app_rw,
                order_items.clone(),
                privilege,
                false,
                None,
                false,
            );
        }
        add_demo_grant(
            &mut app_rw,
            users.clone(),
            Privilege::Select,
            false,
            None,
            false,
        );
        add_demo_grant(
            &mut app_rw,
            order_sequence.clone(),
            Privilege::Usage,
            false,
            None,
            false,
        );
        add_demo_grant(
            &mut app_rw,
            order_sequence,
            Privilege::Select,
            false,
            None,
            false,
        );
        add_demo_grant(
            &mut app_rw,
            public_schema.clone(),
            Privilege::Usage,
            false,
            None,
            false,
        );
        add_demo_grant(
            &mut app_rw,
            database_target.clone(),
            Privilege::Connect,
            false,
            None,
            false,
        );
        add_demo_grant(
            &mut app_rw,
            database_target.clone(),
            Privilege::Temporary,
            false,
            None,
            false,
        );

        let mut readonly = RoleGrants::new();
        for target in [&orders, &order_items, &organizations, &projects] {
            add_demo_grant(
                &mut readonly,
                target.clone(),
                Privilege::Select,
                false,
                None,
                false,
            );
        }
        add_demo_grant(
            &mut readonly,
            public_schema,
            Privilege::Usage,
            false,
            None,
            false,
        );

        let mut analyst = RoleGrants::new();
        add_demo_grant(
            &mut analyst,
            orders.clone(),
            Privilege::Select,
            false,
            Some("readonly"),
            false,
        );
        add_demo_grant(
            &mut analyst,
            organizations.clone(),
            Privilege::Select,
            false,
            Some("readonly"),
            false,
        );
        add_demo_grant(
            &mut analyst,
            projects,
            Privilege::Select,
            false,
            Some("readonly"),
            false,
        );
        add_demo_grant(
            &mut analyst,
            audit_logs.clone(),
            Privilege::Select,
            true,
            None,
            false,
        );
        add_demo_grant(
            &mut analyst,
            database_target,
            Privilege::Connect,
            false,
            None,
            false,
        );

        let mut admin = RoleGrants::new();
        add_demo_grant(&mut admin, orders, Privilege::Select, true, None, true);
        add_demo_grant(&mut admin, users, Privilege::Select, true, None, true);
        add_demo_grant(
            &mut admin,
            audit_logs,
            Privilege::Delete,
            false,
            None,
            false,
        );

        grants.insert(("admin".to_string(), database.to_string()), admin);
        grants.insert(("app_rw".to_string(), database.to_string()), app_rw);
        grants.insert(("analyst".to_string(), database.to_string()), analyst);
        grants.insert(("readonly".to_string(), database.to_string()), readonly);

        Self {
            roles,
            tablespaces,
            grants,
        }
    }

    fn apply_role_change(&mut self, database: &str, change: RoleChange) -> CoreResult<()> {
        let original_name = change
            .original
            .as_ref()
            .map(|details| details.role.name.clone());

        match &original_name {
            None => {
                if self.roles.contains_key(&change.desired.name) {
                    return Err(CoreError::Query(format!(
                        "Role already exists: {}",
                        change.desired.name
                    )));
                }
                self.roles.insert(
                    change.desired.name.clone(),
                    DemoRoleRecord {
                        info: RoleInfo {
                            name: change.desired.name.clone(),
                            comment: change.desired.comment.clone(),
                            attributes: normalized_demo_attributes(&change.desired.attributes),
                            is_system: false,
                        },
                        member_of: Vec::new(),
                        is_current_user: false,
                    },
                );
            }
            Some(old_name) => {
                if !self.roles.contains_key(old_name) {
                    return Err(CoreError::Query(format!("Role not found: {old_name}")));
                }
                if old_name != &change.desired.name {
                    if self.roles.contains_key(&change.desired.name) {
                        return Err(CoreError::Query(format!(
                            "Role already exists: {}",
                            change.desired.name
                        )));
                    }
                    let mut record = self
                        .roles
                        .remove(old_name)
                        .ok_or_else(|| CoreError::Query(format!("Role not found: {old_name}")))?;
                    record.info.name = change.desired.name.clone();
                    self.roles.insert(change.desired.name.clone(), record);

                    for record in self.roles.values_mut() {
                        for member in &mut record.member_of {
                            if member == old_name {
                                *member = change.desired.name.clone();
                            }
                        }
                    }

                    let old_grants = std::mem::take(&mut self.grants);
                    for ((role_name, grant_database), mut map) in old_grants {
                        let new_role = if &role_name == old_name {
                            change.desired.name.clone()
                        } else {
                            role_name
                        };
                        for privileges in map.values_mut() {
                            for existing in privileges.values_mut() {
                                if existing.locked_by.as_deref() == Some(old_name.as_str()) {
                                    existing.locked_by = Some(change.desired.name.clone());
                                }
                            }
                        }
                        self.grants.insert((new_role, grant_database), map);
                    }
                }
                if let Some(record) = self.roles.get_mut(&change.desired.name) {
                    record.info.comment = change.desired.comment.clone();
                    record.info.attributes = normalized_demo_attributes(&change.desired.attributes);
                }
            }
        }

        let key = (change.desired.name.clone(), database.to_string());
        let mut current = self.grants.remove(&key).unwrap_or_default();
        for (target, privileges) in &change.desired.grants {
            let entry = current.entry(target.clone()).or_default();
            for privilege in privileges {
                entry
                    .entry(*privilege)
                    .or_insert_with(|| ExistingPrivilege {
                        grantable: false,
                        locked_by: None,
                        via_ownership: false,
                    });
            }
        }
        current.retain(|target, privileges| {
            privileges.retain(|privilege, existing| {
                let wanted = change
                    .desired
                    .grants
                    .get(target)
                    .is_some_and(|set| set.contains(privilege));
                wanted || existing.locked_by.is_some() || existing.via_ownership
            });
            !privileges.is_empty()
        });
        if !current.is_empty() {
            self.grants.insert(key, current);
        }
        Ok(())
    }
}

fn add_demo_grant(
    grants: &mut RoleGrants,
    target: GrantTarget,
    privilege: Privilege,
    grantable: bool,
    locked_by: Option<&str>,
    via_ownership: bool,
) {
    grants.entry(target).or_default().insert(
        privilege,
        ExistingPrivilege {
            grantable,
            locked_by: locked_by.map(str::to_string),
            via_ownership,
        },
    );
}

fn normalized_demo_attributes(attributes: &RoleAttributes) -> RoleAttributes {
    let mut normalized = attributes.clone();
    if let Some(raw) = &attributes.valid_until {
        normalized.valid_until = Some(normalize_valid_until(raw).unwrap_or_else(|| raw.clone()));
    }
    normalized
}

fn lock_state(state: &Mutex<DemoAdminState>) -> std::sync::MutexGuard<'_, DemoAdminState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Connection provider that answers with the demo dataset.
struct DemoConnection {
    id: Uuid,
    kind: ServiceKind,
    read_only: bool,
    database: String,
    admin: Arc<Mutex<DemoAdminState>>,
}

#[async_trait]
impl ConnectionProvider for DemoConnection {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        self.kind
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        Ok(())
    }

    fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(self)
    }

    fn as_sql_admin(self: Arc<Self>) -> Option<Arc<dyn SqlAdminProvider>> {
        Some(self)
    }
}

#[async_trait]
impl SqlProvider for DemoConnection {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        Ok(vec!["score_rp".to_string(), "postgres".to_string()])
    }

    async fn list_tables(&self, schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
        if let Some(schema) = schema
            && schema != DEMO_SCHEMA
        {
            return Ok(Vec::new());
        }
        Ok(DEMO_SCHEMA_TABLES
            .iter()
            .map(|table| TableRef {
                schema: Some(DEMO_SCHEMA.to_string()),
                name: table.name.to_string(),
                kind: "table".to_string(),
                row_estimate: Some(table.row_estimate),
            })
            .collect())
    }

    async fn list_routines(&self, schema: Option<&str>) -> CoreResult<Vec<RoutineRef>> {
        if let Some(schema) = schema
            && schema != DEMO_SCHEMA
        {
            return Ok(Vec::new());
        }
        Ok(DEMO_ROUTINES
            .iter()
            .map(|routine| RoutineRef {
                schema: Some(DEMO_SCHEMA.to_string()),
                name: routine.name.to_string(),
                kind: routine.kind,
                arguments: Some(routine.arguments.to_string()),
                return_type: routine.return_type.map(str::to_string),
            })
            .collect())
    }

    async fn list_sequences(&self, schema: Option<&str>) -> CoreResult<Vec<SequenceRef>> {
        if let Some(schema) = schema
            && schema != DEMO_SCHEMA
        {
            return Ok(Vec::new());
        }
        Ok(DEMO_SEQUENCES
            .iter()
            .map(|sequence| SequenceRef {
                schema: Some(DEMO_SCHEMA.to_string()),
                name: sequence.name.to_string(),
                data_type: sequence.data_type.to_string(),
                start_value: Some(sequence.start_value.to_string()),
                increment: Some(sequence.increment.to_string()),
                current_value: None,
            })
            .collect())
    }

    async fn get_routine_definition(&self, routine: &RoutineRef) -> CoreResult<String> {
        let schema = routine.schema.as_deref().unwrap_or(DEMO_SCHEMA);
        let definition = if schema == DEMO_SCHEMA {
            DEMO_ROUTINES.iter().find(|def| {
                def.name == routine.name
                    && def.kind == routine.kind
                    && routine
                        .arguments
                        .as_deref()
                        .is_none_or(|arguments| arguments == def.arguments)
            })
        } else {
            None
        };
        let Some(definition) = definition else {
            let display = match routine.schema.as_deref() {
                Some(schema) if !schema.is_empty() => format!("{schema}.{}", routine.name),
                _ => routine.name.clone(),
            };
            return Err(CoreError::Query(format!(
                "Routine not found: {display} (refresh the explorer)"
            )));
        };
        Ok(definition.definition.to_string())
    }

    async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
        if let Some(def) = demo_table_by_name(&table.name) {
            return Ok(def
                .columns
                .iter()
                .map(|column| ColumnMeta {
                    name: column.name.to_string(),
                    type_name: Some(column.sql_type.to_string()),
                    nullable: Some(column.nullable),
                })
                .collect());
        }
        Ok(demo_result_for(&table.name).columns)
    }

    async fn describe_object(&self, name: &str) -> CoreResult<ObjectDetails> {
        if name.trim().is_empty() {
            return Err(CoreError::Query(
                "Object name must not be empty".to_string(),
            ));
        }
        let parts = parse_object_name(name, Dialect::Postgres)
            .ok_or_else(|| CoreError::Query(format!("Invalid object name: {name}")))?;
        let (schema, table) = match parts.as_slice() {
            [table] => (DEMO_SCHEMA, table.as_str()),
            [schema, table] => (schema.as_str(), table.as_str()),
            [_, schema, table] => (schema.as_str(), table.as_str()),
            _ => return Err(CoreError::Query(format!("Invalid object name: {name}"))),
        };
        if schema != DEMO_SCHEMA {
            return Err(CoreError::Query(format!("Object not found: {name}")));
        }
        if let Some(def) = demo_table_by_name(table) {
            return Ok(demo_object_details(def));
        }
        legacy_object_details(table)
            .ok_or_else(|| CoreError::Query(format!("Object not found: {name}")))
    }

    async fn load_diagram(&self, scope: DiagramScope) -> CoreResult<DiagramSchema> {
        match scope {
            DiagramScope::Database => {
                let selected: Vec<&DemoTableDef> = DEMO_SCHEMA_TABLES.iter().collect();
                Ok(demo_diagram_for_tables(&selected))
            }
            DiagramScope::Schema(schema) => {
                let selected: Vec<&DemoTableDef> = if schema == DEMO_SCHEMA {
                    DEMO_SCHEMA_TABLES.iter().collect()
                } else {
                    Vec::new()
                };
                Ok(demo_diagram_for_tables(&selected))
            }
            DiagramScope::Table(table_id) => {
                if let Some(selected) = demo_table_scope(&table_id) {
                    return Ok(demo_diagram_for_tables(&selected));
                }
                let schema = if table_id.schema.is_empty() {
                    DEMO_SCHEMA
                } else {
                    table_id.schema.as_str()
                };
                if schema == DEMO_SCHEMA
                    && let Some(details) = legacy_object_details(&table_id.name)
                {
                    return Ok(legacy_diagram_for_table(&details));
                }
                Err(CoreError::Query(format!("Object not found: {table_id}")))
            }
            DiagramScope::Tables(ids) => {
                if ids.is_empty() {
                    return Err(CoreError::Query(
                        "None of the selected tables were found".into(),
                    ));
                }
                let mut selected: Vec<&DemoTableDef> = Vec::new();
                for id in &ids {
                    let schema = if id.schema.is_empty() {
                        DEMO_SCHEMA
                    } else {
                        id.schema.as_str()
                    };
                    if schema != DEMO_SCHEMA {
                        continue;
                    }
                    let Some(def) = demo_table_by_name(&id.name) else {
                        continue;
                    };
                    if !selected.iter().any(|existing| existing.name == def.name) {
                        selected.push(def);
                    }
                }
                if selected.is_empty() {
                    return Err(CoreError::Query(
                        "None of the selected tables were found".into(),
                    ));
                }
                Ok(demo_diagram_for_tables(&selected))
            }
        }
    }

    async fn execute(&self, request: QueryRequest) -> CoreResult<TabularResult> {
        Ok(demo_result_for(&request.sql))
    }

    async fn explain(&self, req: ExplainRequest) -> CoreResult<ExecutionPlan> {
        ensure_explainable(
            &req.sql,
            req.mode,
            req.effective_read_only(self.read_only),
            Dialect::Postgres,
        )?;
        let mut plan = parse_postgres_plan(demo_plan_json(req.mode))?;
        plan.mode = req.mode;
        Ok(plan)
    }
}

#[async_trait]
impl SqlAdminProvider for DemoConnection {
    fn admin_object_kinds(&self) -> &'static [AdminObjectKind] {
        &[AdminObjectKind::Roles, AdminObjectKind::Tablespaces]
    }

    async fn list_admin_objects(&self, kind: AdminObjectKind) -> CoreResult<AdminObjectList> {
        let state = lock_state(&self.admin);
        match kind {
            AdminObjectKind::Roles => Ok(AdminObjectList {
                objects: state
                    .roles
                    .values()
                    .map(|record| AdminObject::Role(record.info.clone()))
                    .collect(),
                partial: false,
            }),
            AdminObjectKind::Tablespaces => Ok(AdminObjectList {
                objects: state
                    .tablespaces
                    .iter()
                    .cloned()
                    .map(AdminObject::Tablespace)
                    .collect(),
                partial: false,
            }),
            _ => Err(CoreError::Unsupported(
                "admin object kind is not supported by the demo provider",
            )),
        }
    }

    async fn role_details(&self, role: &str) -> CoreResult<RoleDetails> {
        let state = lock_state(&self.admin);
        let record = state
            .roles
            .get(role)
            .cloned()
            .ok_or_else(|| CoreError::Query(format!("Role not found: {role}")))?;
        let grants = state
            .grants
            .get(&(role.to_string(), self.database.clone()))
            .cloned()
            .unwrap_or_default();
        Ok(RoleDetails {
            role: record.info,
            member_of: record.member_of,
            grants,
            server_version: 160_000,
            is_current_user: record.is_current_user,
        })
    }

    async fn apply_role_change(&self, change: RoleChange) -> CoreResult<()> {
        ensure_writable(self.read_only)?;
        validate_role_change(&change).map_err(|errors| {
            let message = errors
                .iter()
                .map(|error| format!("{}: {}", error.field, error.message))
                .collect::<Vec<_>>()
                .join("; ");
            CoreError::Query(format!("invalid role change: {message}"))
        })?;
        let mut state = lock_state(&self.admin);
        state.apply_role_change(&self.database, change)
    }
}

/// Factory for [`DemoConnection`].
#[derive(Default)]
pub struct DemoPostgresFactory {
    states: Arc<Mutex<HashMap<Uuid, Arc<Mutex<DemoAdminState>>>>>,
}

#[async_trait]
impl ProviderFactory for DemoPostgresFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Postgres
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let database = profile
            .database
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "score_rp".to_string());
        let admin = {
            let mut states = self
                .states
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            states
                .entry(profile.id)
                .or_insert_with(|| Arc::new(Mutex::new(DemoAdminState::seeded(&database))))
                .clone()
        };
        Ok(Arc::new(DemoConnection {
            id: profile.id,
            kind: profile.kind,
            read_only: profile.read_only,
            database,
            admin,
        }))
    }
}

fn demo_credentials(profile_id: Uuid) -> AuthMethod {
    AuthMethod::Credentials {
        username: "kestrel".to_string(),
        secret_key: SecretKey::for_profile(profile_id),
    }
}

/// The two Postgres profiles seeded by the demo mode.
pub fn profiles() -> Vec<ConnectionProfile> {
    let mut score = ConnectionProfile::new(
        "score",
        ServiceKind::Postgres,
        Environment::Dev,
        "127.0.0.1",
        demo_credentials(Uuid::nil()),
    );
    score.auth = demo_credentials(score.id);
    score.database = Some("score_rp".to_string());
    score.read_only = false;

    let mut billing = ConnectionProfile::new(
        "billing-prod",
        ServiceKind::Postgres,
        Environment::Prod,
        "db.prod.internal",
        demo_credentials(Uuid::nil()),
    );
    billing.auth = demo_credentials(billing.id);
    billing.database = Some("billing".to_string());
    billing.read_only = true;

    vec![score, billing]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use kestrel_core::{RoleSpec, SecretText};

    use super::*;

    #[tokio::test]
    async fn demo_explain_returns_parsed_plans_for_both_modes() {
        let factory = DemoPostgresFactory::default();
        let profile = profiles().remove(0);
        let provider = factory
            .connect(&profile, Arc::new(kestrel_core::InMemorySecretStore::new()))
            .await
            .expect("demo connect");
        let sql = provider.clone().as_sql().expect("sql capability");

        for mode in [ExplainMode::Estimated, ExplainMode::Actual] {
            let plan = sql
                .explain(ExplainRequest::new(DEMO_QUERY, mode))
                .await
                .expect("demo explain");
            assert_eq!(plan.mode, mode);
            assert_eq!(plan.dialect, Dialect::Postgres);
            assert!(plan.parse_error.is_none());
            assert!(plan.nodes.iter().any(|node| node.operator == "Hash Join"));
            assert!(plan.bottlenecks.iter().any(|bottleneck| {
                plan.node(bottleneck.node_id)
                    .is_some_and(|node| node.operator.contains("Seq Scan"))
            }));
        }
    }

    #[tokio::test]
    async fn demo_explain_rejects_leading_explain() {
        let factory = DemoPostgresFactory::default();
        let profile = profiles().remove(0);
        let provider = factory
            .connect(&profile, Arc::new(kestrel_core::InMemorySecretStore::new()))
            .await
            .expect("demo connect");
        let sql = provider.clone().as_sql().expect("sql capability");
        let err = sql
            .explain(ExplainRequest::new(
                "EXPLAIN SELECT 1",
                ExplainMode::Estimated,
            ))
            .await
            .expect_err("leading EXPLAIN must be rejected");
        assert!(matches!(err, kestrel_core::CoreError::Query(_)));
    }

    async fn demo_sql_provider() -> Arc<dyn SqlProvider> {
        let factory = DemoPostgresFactory::default();
        let profile = profiles().remove(0);
        let provider = factory
            .connect(&profile, Arc::new(kestrel_core::InMemorySecretStore::new()))
            .await
            .expect("demo connect");
        provider.clone().as_sql().expect("sql capability")
    }

    #[tokio::test]
    async fn demo_describe_object_returns_full_catalog_details() {
        let sql = demo_sql_provider().await;
        let orders = sql
            .describe_object("public.orders")
            .await
            .expect("describe orders");
        assert_eq!(orders.schema, "public");
        assert_eq!(orders.name, "orders");
        assert_eq!(orders.kind, "table");
        assert_eq!(orders.row_estimate, Some(18_400));
        assert!(orders.columns.iter().any(|column| {
            column.name == "id" && column.is_pk && column.identity && !column.nullable
        }));
        assert!(
            orders
                .columns
                .iter()
                .any(|column| column.name == "status" && column.default.is_some())
        );
        assert!(orders.indexes.iter().any(|index| {
            index.name == "orders_pkey" && index.primary && index.columns == vec!["id"]
        }));
        let composite = orders
            .foreign_keys
            .iter()
            .find(|foreign_key| foreign_key.name == "fk_orders_project")
            .expect("composite foreign key");
        assert_eq!(composite.columns, vec!["organization_id", "project_id"]);
        assert_eq!(composite.ref_table, "projects");
        assert_eq!(composite.ref_columns, vec!["organization_id", "id"]);
        assert!(
            orders
                .referenced_by
                .iter()
                .any(|foreign_key| foreign_key.name == "fk_order_items_order")
        );

        let unqualified = sql
            .describe_object("organizations")
            .await
            .expect("describe unqualified");
        assert_eq!(unqualified.name, "organizations");
        assert!(
            unqualified
                .referenced_by
                .iter()
                .any(|foreign_key| foreign_key.name == "fk_projects_organization")
        );
        assert!(
            unqualified
                .referenced_by
                .iter()
                .any(|foreign_key| foreign_key.name == "fk_orders_organization")
        );

        assert!(matches!(
            sql.describe_object("").await,
            Err(CoreError::Query(_))
        ));
        assert!(matches!(
            sql.describe_object("not a name").await,
            Err(CoreError::Query(_))
        ));
        assert!(matches!(
            sql.describe_object("public.missing_table").await,
            Err(CoreError::Query(_))
        ));

        let legacy = sql
            .describe_object("public.characters")
            .await
            .expect("legacy demo table still described");
        assert_eq!(legacy.name, "characters");
        assert!(!legacy.columns.is_empty());
    }

    #[tokio::test]
    async fn demo_lists_tables_routines_and_sequences() {
        let sql = demo_sql_provider().await;

        let tables = sql
            .list_tables(Some("public"))
            .await
            .expect("list demo tables");
        let orders = tables
            .iter()
            .find(|table| table.name == "orders")
            .expect("orders table");
        assert_eq!(orders.row_estimate, Some(18_400));
        let users = tables
            .iter()
            .find(|table| table.name == "users")
            .expect("users table");
        assert_eq!(users.row_estimate, Some(1_250));
        assert!(
            sql.list_tables(Some("other"))
                .await
                .expect("other schema")
                .is_empty()
        );

        let routines = sql
            .list_routines(Some("public"))
            .await
            .expect("list routines");
        assert_eq!(routines.len(), 3);
        let order_total = routines
            .iter()
            .find(|routine| routine.name == "order_total")
            .expect("order_total routine");
        assert_eq!(order_total.kind, RoutineKind::Function);
        assert_eq!(order_total.arguments.as_deref(), Some("p_order_id bigint"));
        assert_eq!(order_total.return_type.as_deref(), Some("numeric(14,2)"));

        let archive = routines
            .iter()
            .find(|routine| routine.name == "archive_audit_logs")
            .expect("archive_audit_logs routine");
        assert_eq!(archive.kind, RoutineKind::Procedure);
        assert_eq!(
            archive.arguments.as_deref(),
            Some("p_before timestamp with time zone")
        );
        assert_eq!(archive.return_type, None);

        let order_ddl = sql
            .get_routine_definition(order_total)
            .await
            .expect("order_total definition");
        assert!(order_ddl.contains("CREATE OR REPLACE FUNCTION public.order_total"));
        assert!(order_ddl.contains("FROM public.order_items"));
        assert!(order_ddl.trim_end().ends_with(';'));

        let display_ddl = sql
            .get_routine_definition(
                routines
                    .iter()
                    .find(|routine| routine.name == "user_display_label")
                    .expect("user_display_label routine"),
            )
            .await
            .expect("user_display_label definition");
        assert!(display_ddl.contains("CREATE OR REPLACE FUNCTION public.user_display_label"));
        assert!(display_ddl.contains("FROM public.users"));

        let archive_ddl = sql
            .get_routine_definition(archive)
            .await
            .expect("archive_audit_logs definition");
        assert!(archive_ddl.contains("CREATE OR REPLACE PROCEDURE public.archive_audit_logs"));
        assert!(archive_ddl.contains("DELETE FROM public.audit_logs"));

        let missing = RoutineRef {
            schema: Some("public".to_string()),
            name: "missing_routine".to_string(),
            kind: RoutineKind::Function,
            arguments: Some("".to_string()),
            return_type: None,
        };
        assert!(matches!(
            sql.get_routine_definition(&missing).await,
            Err(CoreError::Query(_))
        ));

        let sequences = sql.list_sequences(None).await.expect("list sequences");
        assert_eq!(sequences.len(), 2);
        let order_seq = sequences
            .iter()
            .find(|sequence| sequence.name == "order_number_seq")
            .expect("order_number_seq");
        assert_eq!(order_seq.schema.as_deref(), Some("public"));
        assert_eq!(order_seq.data_type, "bigint");
        assert_eq!(order_seq.start_value.as_deref(), Some("1000"));
        assert_eq!(order_seq.increment.as_deref(), Some("1"));
        assert_eq!(order_seq.current_value, None);
        assert!(
            sql.list_sequences(Some("other"))
                .await
                .expect("other schema sequences")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn demo_describe_object_includes_triggers() {
        let sql = demo_sql_provider().await;

        let orders = sql
            .describe_object("public.orders")
            .await
            .expect("describe orders");
        let order_trigger = orders
            .triggers
            .iter()
            .find(|trigger| trigger.name == "trg_orders_set_placed_at")
            .expect("orders trigger");
        assert_eq!(order_trigger.timing, "BEFORE");
        assert_eq!(order_trigger.events, vec!["INSERT"]);
        assert!(order_trigger.enabled);

        let users = sql
            .describe_object("public.users")
            .await
            .expect("describe users");
        let user_trigger = users
            .triggers
            .iter()
            .find(|trigger| trigger.name == "trg_users_touch_audit")
            .expect("users trigger");
        assert_eq!(user_trigger.timing, "AFTER");
        assert_eq!(user_trigger.events, vec!["INSERT", "UPDATE"]);
        assert!(user_trigger.enabled);

        let organizations = sql
            .describe_object("public.organizations")
            .await
            .expect("describe organizations");
        assert!(organizations.triggers.is_empty());

        let legacy = sql
            .describe_object("public.characters")
            .await
            .expect("describe legacy table");
        assert!(legacy.triggers.is_empty());
    }

    #[tokio::test]
    async fn demo_load_diagram_supports_all_scopes() {
        let sql = demo_sql_provider().await;

        let database = sql
            .load_diagram(DiagramScope::Database)
            .await
            .expect("database diagram");
        assert_eq!(database.tables.len(), 8);
        assert!(!database.relations.is_empty());
        assert!(!database.truncated);
        let composite = database
            .relations
            .iter()
            .find(|relation| relation.name == "fk_order_items_order")
            .expect("composite relation");
        assert_eq!(composite.from_columns, vec!["organization_id", "order_id"]);
        assert_eq!(composite.to_columns, vec!["organization_id", "id"]);
        let users = database
            .tables
            .iter()
            .find(|table| table.id.name == "users")
            .expect("users table");
        assert!(
            users
                .columns
                .iter()
                .any(|column| column.name == "organization_id" && column.is_fk)
        );
        assert!(
            users
                .columns
                .iter()
                .any(|column| column.name == "email" && !column.is_pk)
        );

        let schema = sql
            .load_diagram(DiagramScope::Schema("public".to_string()))
            .await
            .expect("schema diagram");
        assert_eq!(schema.tables.len(), 8);
        assert_eq!(schema.relations.len(), database.relations.len());

        let empty = sql
            .load_diagram(DiagramScope::Schema("other".to_string()))
            .await
            .expect("other schema diagram");
        assert!(empty.tables.is_empty());
        assert!(empty.relations.is_empty());
        assert!(!empty.truncated);

        let focus = sql
            .load_diagram(DiagramScope::Table(TableId {
                schema: "public".to_string(),
                name: "orders".to_string(),
            }))
            .await
            .expect("orders diagram");
        let names: HashSet<&str> = focus
            .tables
            .iter()
            .map(|table| table.id.name.as_str())
            .collect();
        assert_eq!(
            names,
            HashSet::from(["orders", "organizations", "projects", "order_items"])
        );
        assert_eq!(focus.tables[0].id.name, "orders");
        let relation_names: HashSet<&str> = focus
            .relations
            .iter()
            .map(|relation| relation.name.as_str())
            .collect();
        assert_eq!(
            relation_names,
            HashSet::from([
                "fk_orders_organization",
                "fk_orders_project",
                "fk_order_items_order",
                "fk_projects_organization"
            ])
        );

        let child_focus = sql
            .load_diagram(DiagramScope::Table(TableId {
                schema: "public".to_string(),
                name: "order_items".to_string(),
            }))
            .await
            .expect("order_items diagram");
        let names: HashSet<&str> = child_focus
            .tables
            .iter()
            .map(|table| table.id.name.as_str())
            .collect();
        assert_eq!(names, HashSet::from(["order_items", "orders"]));
        assert_eq!(child_focus.relations.len(), 1);
        assert_eq!(child_focus.relations[0].name, "fk_order_items_order");

        let legacy_focus = sql
            .load_diagram(DiagramScope::Table(TableId {
                schema: "public".to_string(),
                name: "characters".to_string(),
            }))
            .await
            .expect("legacy table diagram");
        assert_eq!(legacy_focus.tables.len(), 1);
        assert_eq!(legacy_focus.tables[0].id.name, "characters");
        assert!(legacy_focus.relations.is_empty());

        assert!(matches!(
            sql.load_diagram(DiagramScope::Table(TableId {
                schema: "public".to_string(),
                name: "missing".to_string(),
            }))
            .await,
            Err(CoreError::Query(_))
        ));
    }

    #[tokio::test]
    async fn demo_load_diagram_selected_tables_keep_only_relations_between_them() {
        let sql = demo_sql_provider().await;
        let selected = sql
            .load_diagram(DiagramScope::tables(vec![
                TableId {
                    schema: "public".to_string(),
                    name: "orders".to_string(),
                },
                TableId {
                    schema: "public".to_string(),
                    name: "organizations".to_string(),
                },
                TableId {
                    schema: "public".to_string(),
                    name: "orders".to_string(),
                },
            ]))
            .await
            .expect("selected tables diagram");
        let names: HashSet<&str> = selected
            .tables
            .iter()
            .map(|table| table.id.name.as_str())
            .collect();
        assert_eq!(names, HashSet::from(["orders", "organizations"]));
        let relations: HashSet<&str> = selected
            .relations
            .iter()
            .map(|relation| relation.name.as_str())
            .collect();
        assert_eq!(relations, HashSet::from(["fk_orders_organization"]));

        assert!(matches!(
            sql.load_diagram(DiagramScope::Tables(Vec::new())).await,
            Err(CoreError::Query(_))
        ));
        assert!(matches!(
            sql.load_diagram(DiagramScope::Tables(vec![TableId {
                schema: "public".to_string(),
                name: "missing".to_string(),
            }]))
            .await,
            Err(CoreError::Query(_))
        ));
    }

    fn admin_change(
        original: Option<RoleDetails>,
        desired: RoleSpec,
        password: Option<SecretText>,
    ) -> RoleChange {
        RoleChange {
            original,
            desired,
            password,
        }
    }

    #[tokio::test]
    async fn demo_admin_seeds_roles_tablespaces_and_locked_grants() {
        let factory = DemoPostgresFactory::default();
        let profile = profiles().remove(0);
        let provider = factory
            .connect(&profile, Arc::new(kestrel_core::InMemorySecretStore::new()))
            .await
            .expect("demo connect");
        let admin = provider.clone().as_sql_admin().expect("admin capability");
        assert_eq!(
            admin.admin_object_kinds(),
            &[AdminObjectKind::Roles, AdminObjectKind::Tablespaces]
        );

        let roles = admin
            .list_admin_objects(AdminObjectKind::Roles)
            .await
            .expect("list roles");
        assert!(!roles.partial);
        let names: Vec<&str> = roles.objects.iter().map(AdminObject::name).collect();
        assert_eq!(
            names,
            vec!["admin", "analyst", "app_rw", "pg_read_all_data", "readonly"]
        );
        let pg_role = roles
            .objects
            .iter()
            .find(|object| object.name() == "pg_read_all_data")
            .expect("system role");
        match pg_role {
            AdminObject::Role(role) => assert!(role.is_system),
            other => panic!("unexpected object: {other:?}"),
        }

        let tablespaces = admin
            .list_admin_objects(AdminObjectKind::Tablespaces)
            .await
            .expect("list tablespaces");
        let tablespace_names: Vec<&str> =
            tablespaces.objects.iter().map(AdminObject::name).collect();
        assert_eq!(
            tablespace_names,
            vec!["pg_default", "pg_global", "fast_ssd"]
        );

        let analyst = admin
            .role_details("analyst")
            .await
            .expect("analyst details");
        assert_eq!(analyst.member_of, vec!["readonly"]);
        assert!(analyst.role.attributes.can_login);
        assert!(analyst.role.attributes.valid_until.is_some());
        let orders = GrantTarget::Table {
            schema: "public".to_string(),
            name: "orders".to_string(),
        };
        let select = analyst
            .grants
            .get(&orders)
            .and_then(|privileges| privileges.get(&Privilege::Select))
            .expect("analyst orders select");
        assert_eq!(select.locked_by.as_deref(), Some("readonly"));
        assert!(matches!(
            admin.role_details("missing_role").await,
            Err(CoreError::Query(_))
        ));
        assert!(matches!(
            admin
                .list_admin_objects(AdminObjectKind::ServerPrincipals)
                .await,
            Err(CoreError::Unsupported(_))
        ));
    }

    #[tokio::test]
    async fn demo_admin_creates_modifies_and_renames_roles() {
        let factory = DemoPostgresFactory::default();
        let profile = profiles().remove(0);
        let provider = factory
            .connect(&profile, Arc::new(kestrel_core::InMemorySecretStore::new()))
            .await
            .expect("demo connect");
        let admin = provider.clone().as_sql_admin().expect("admin capability");
        let orders = GrantTarget::Table {
            schema: "public".to_string(),
            name: "orders".to_string(),
        };

        let desired = RoleSpec {
            name: "new_role".to_string(),
            comment: Some("Fresh role".to_string()),
            attributes: RoleAttributes {
                can_login: true,
                connection_limit: 5,
                valid_until: Some("2030-01-01".to_string()),
                ..RoleAttributes::default()
            },
            grants: BTreeMap::from([(orders.clone(), BTreeSet::from([Privilege::Select]))]),
        };
        admin
            .apply_role_change(admin_change(
                None,
                desired,
                Some(SecretText::new("super-secret-password")),
            ))
            .await
            .expect("create role");
        let created = admin
            .role_details("new_role")
            .await
            .expect("created details");
        assert_eq!(created.role.comment.as_deref(), Some("Fresh role"));
        assert_eq!(created.role.attributes.connection_limit, 5);
        assert_eq!(
            created.role.attributes.valid_until.as_deref(),
            Some("2030-01-01 00:00:00+00")
        );
        assert!(
            created
                .grants
                .get(&orders)
                .unwrap()
                .contains_key(&Privilege::Select)
        );

        // Password is never retained in state.
        let debug = format!(
            "{:?}",
            factory
                .states
                .lock()
                .unwrap()
                .get(&profile.id)
                .expect("state")
                .lock()
                .unwrap()
        );
        assert!(!debug.contains("super-secret-password"));

        // Modify attributes/comment and grant diff.
        let mut modified_spec = RoleSpec {
            name: "new_role".to_string(),
            comment: None,
            attributes: RoleAttributes {
                can_login: false,
                connection_limit: -1,
                ..RoleAttributes::default()
            },
            grants: BTreeMap::from([(
                orders.clone(),
                BTreeSet::from([Privilege::Select, Privilege::Insert]),
            )]),
        };
        admin
            .apply_role_change(admin_change(
                Some(created.clone()),
                modified_spec.clone(),
                None,
            ))
            .await
            .expect("modify role");
        let modified = admin
            .role_details("new_role")
            .await
            .expect("modified details");
        assert!(!modified.role.attributes.can_login);
        assert_eq!(modified.role.attributes.connection_limit, -1);
        assert_eq!(modified.role.comment, None);
        assert!(
            modified
                .grants
                .get(&orders)
                .unwrap()
                .contains_key(&Privilege::Insert)
        );

        // Rename moves grants to the new role name.
        modified_spec.name = "renamed_role".to_string();
        admin
            .apply_role_change(admin_change(Some(modified), modified_spec, None))
            .await
            .expect("rename role");
        assert!(matches!(
            admin.role_details("new_role").await,
            Err(CoreError::Query(_))
        ));
        let renamed = admin
            .role_details("renamed_role")
            .await
            .expect("renamed details");
        assert_eq!(renamed.role.name, "renamed_role");
        assert!(
            renamed
                .grants
                .get(&orders)
                .unwrap()
                .contains_key(&Privilege::Select)
        );
        assert!(
            renamed
                .grants
                .get(&orders)
                .unwrap()
                .contains_key(&Privilege::Insert)
        );

        // Duplicate creation and invalid names are rejected.
        let duplicate = RoleSpec {
            name: "renamed_role".to_string(),
            comment: None,
            attributes: RoleAttributes::default(),
            grants: BTreeMap::new(),
        };
        assert!(matches!(
            admin
                .apply_role_change(admin_change(None, duplicate, None))
                .await,
            Err(CoreError::Query(_))
        ));
        let invalid = RoleSpec {
            name: "pg_forbidden".to_string(),
            comment: None,
            attributes: RoleAttributes::default(),
            grants: BTreeMap::new(),
        };
        assert!(matches!(
            admin
                .apply_role_change(admin_change(None, invalid, None))
                .await,
            Err(CoreError::Query(_))
        ));
    }

    #[tokio::test]
    async fn demo_admin_state_is_shared_across_sessions() {
        let factory = DemoPostgresFactory::default();
        let profile = profiles().remove(0);
        let secrets: Arc<dyn SecretStore> = Arc::new(kestrel_core::InMemorySecretStore::new());
        let first = factory
            .connect(&profile, secrets.clone())
            .await
            .expect("first");
        let second = factory.connect(&profile, secrets).await.expect("second");
        let first_admin = first.as_sql_admin().expect("first admin");
        let second_admin = second.as_sql_admin().expect("second admin");

        let desired = RoleSpec {
            name: "shared_role".to_string(),
            comment: Some("Created in one session".to_string()),
            attributes: RoleAttributes {
                can_login: true,
                ..RoleAttributes::default()
            },
            grants: BTreeMap::new(),
        };
        first_admin
            .apply_role_change(admin_change(None, desired, None))
            .await
            .expect("create role");
        let seen = second_admin
            .role_details("shared_role")
            .await
            .expect("second session sees role");
        assert_eq!(seen.role.comment.as_deref(), Some("Created in one session"));

        // Renaming a seeded role updates references in the shared state.
        let readonly = second_admin
            .role_details("readonly")
            .await
            .expect("readonly");
        let renamed_spec = RoleSpec {
            name: "read_only_role".to_string(),
            comment: readonly.role.comment.clone(),
            attributes: readonly.role.attributes.clone(),
            grants: readonly
                .grants
                .iter()
                .map(|(target, privileges)| (target.clone(), privileges.keys().copied().collect()))
                .collect(),
        };
        second_admin
            .apply_role_change(admin_change(Some(readonly), renamed_spec, None))
            .await
            .expect("rename readonly");
        let analyst = first_admin.role_details("analyst").await.expect("analyst");
        assert_eq!(analyst.member_of, vec!["read_only_role"]);
    }

    #[tokio::test]
    async fn demo_admin_rejects_read_only_connection_before_mutation() {
        let factory = DemoPostgresFactory::default();
        let profile = profiles().remove(1);
        assert!(profile.read_only);
        let provider = factory
            .connect(&profile, Arc::new(kestrel_core::InMemorySecretStore::new()))
            .await
            .expect("demo connect");
        let admin = provider.as_sql_admin().expect("admin capability");
        let desired = RoleSpec {
            name: "blocked_role".to_string(),
            comment: None,
            attributes: RoleAttributes::default(),
            grants: BTreeMap::new(),
        };
        let err = admin
            .apply_role_change(admin_change(None, desired, None))
            .await
            .expect_err("read-only demo must reject writes");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)), "{err:?}");
        assert!(matches!(
            admin.role_details("blocked_role").await,
            Err(CoreError::Query(_))
        ));
    }
}
