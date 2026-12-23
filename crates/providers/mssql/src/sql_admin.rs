//! SQL Server administration reads (principals, linked servers and permissions).

use async_trait::async_trait;
use kestrel_core::{
    AdminObject, AdminObjectKind, AdminObjectList, CoreError, CoreResult, LinkedServerInfo,
    PrincipalDetails, PrincipalInfo, PrincipalPermission, SqlAdminProvider,
};
use tiberius::{Row, ToSql};

use crate::conn;
use crate::metadata;
use crate::provider::MssqlProvider;

fn required_str(row: &Row, column: &str) -> CoreResult<String> {
    let value: Option<&str> = row.try_get(column).map_err(conn::map_tiberius_error)?;
    value
        .map(str::to_string)
        .ok_or_else(|| CoreError::Query(format!("query returned a NULL {column}")))
}

fn optional_str(row: &Row, column: &str) -> CoreResult<Option<String>> {
    let value: Option<&str> = row.try_get(column).map_err(conn::map_tiberius_error)?;
    Ok(value.map(str::to_string))
}

fn bool_value(row: &Row, column: &str) -> CoreResult<bool> {
    let value: Option<bool> = row.try_get(column).map_err(conn::map_tiberius_error)?;
    Ok(value.unwrap_or(false))
}

fn map_principal_row(row: &Row) -> CoreResult<PrincipalInfo> {
    Ok(PrincipalInfo {
        name: required_str(row, "name")?,
        type_code: required_str(row, "type_code")?,
        type_desc: required_str(row, "type_desc")?,
        is_role: bool_value(row, "is_role")?,
        is_fixed: bool_value(row, "is_fixed")?,
        is_disabled: bool_value(row, "is_disabled")?,
        default_database: optional_str(row, "default_database")?,
        default_schema: optional_str(row, "default_schema")?,
        login_name: optional_str(row, "login_name")?,
        owner: optional_str(row, "owner")?,
    })
}

fn map_linked_server_row(row: &Row) -> CoreResult<LinkedServerInfo> {
    Ok(LinkedServerInfo {
        name: required_str(row, "name")?,
        product: optional_str(row, "product")?,
        provider: optional_str(row, "provider")?,
        data_source: optional_str(row, "data_source")?,
        catalog: optional_str(row, "catalog")?,
    })
}

fn map_permission_row(row: &Row) -> CoreResult<PrincipalPermission> {
    Ok(PrincipalPermission {
        state: required_str(row, "state")?,
        permission: required_str(row, "permission")?,
        class: required_str(row, "class")?,
        securable: optional_str(row, "securable")?,
    })
}

fn rows_are_partial(rows: &[Row]) -> CoreResult<bool> {
    let Some(row) = rows.first() else {
        return Ok(true);
    };
    let can_view_all: Option<i32> = row
        .try_get("can_view_all")
        .map_err(conn::map_tiberius_error)?;
    Ok(can_view_all.unwrap_or(0) != 1)
}

#[async_trait]
impl SqlAdminProvider for MssqlProvider {
    fn admin_object_kinds(&self) -> &'static [AdminObjectKind] {
        &[
            AdminObjectKind::ServerPrincipals,
            AdminObjectKind::LinkedServers,
            AdminObjectKind::DatabasePrincipals,
        ]
    }

    async fn list_admin_objects(&self, kind: AdminObjectKind) -> CoreResult<AdminObjectList> {
        match kind {
            AdminObjectKind::ServerPrincipals => {
                let rows = self
                    .admin_query(metadata::LIST_SERVER_PRINCIPALS, &[])
                    .await?;
                let partial = rows_are_partial(&rows)?;
                let objects = rows
                    .iter()
                    .map(|row| Ok(AdminObject::Principal(map_principal_row(row)?)))
                    .collect::<CoreResult<Vec<_>>>()?;
                Ok(AdminObjectList { objects, partial })
            }
            AdminObjectKind::LinkedServers => {
                let rows = self.admin_query(metadata::LIST_LINKED_SERVERS, &[]).await?;
                let objects = rows
                    .iter()
                    .map(|row| Ok(AdminObject::LinkedServer(map_linked_server_row(row)?)))
                    .collect::<CoreResult<Vec<_>>>()?;
                Ok(AdminObjectList {
                    objects,
                    partial: false,
                })
            }
            AdminObjectKind::DatabasePrincipals => {
                let rows = self
                    .admin_query(metadata::LIST_DATABASE_PRINCIPALS, &[])
                    .await?;
                let partial = rows_are_partial(&rows)?;
                let objects = rows
                    .iter()
                    .map(|row| Ok(AdminObject::Principal(map_principal_row(row)?)))
                    .collect::<CoreResult<Vec<_>>>()?;
                Ok(AdminObjectList { objects, partial })
            }
            _ => Err(CoreError::Unsupported(
                "admin object kind is not supported by SQL Server",
            )),
        }
    }

    async fn principal_details(
        &self,
        kind: AdminObjectKind,
        name: &str,
    ) -> CoreResult<PrincipalDetails> {
        let (roles_sql, permissions_sql) = match kind {
            AdminObjectKind::ServerPrincipals => (
                metadata::SERVER_PRINCIPAL_ROLES,
                metadata::SERVER_PRINCIPAL_PERMISSIONS,
            ),
            AdminObjectKind::DatabasePrincipals => (
                metadata::DATABASE_PRINCIPAL_ROLES,
                metadata::DATABASE_PRINCIPAL_PERMISSIONS,
            ),
            _ => {
                return Err(CoreError::Unsupported(
                    "principal details are only supported for server and database principals",
                ));
            }
        };

        let name = name.to_string();
        let params: [&dyn ToSql; 1] = [&name];
        let role_rows = self.admin_query(roles_sql, &params).await?;
        let member_of = role_rows
            .iter()
            .map(|row| required_str(row, "role_name"))
            .collect::<CoreResult<Vec<_>>>()?;
        let permission_rows = self.admin_query(permissions_sql, &params).await?;
        let permissions = permission_rows
            .iter()
            .map(map_permission_row)
            .collect::<CoreResult<Vec<_>>>()?;

        Ok(PrincipalDetails {
            member_of,
            permissions,
        })
    }
}
