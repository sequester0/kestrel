//! Extra Lucide icons and the Kestrel brand mark embedded by Kestrel.
//!
//! The default [`gpui_kit::assets::Assets`] bundle only carries the icons the component library
//! draws itself. Kestrel additionally uses database and console glyphs plus its own logo, so the
//! application asset source composes this bundle over the default one.

use std::borrow::Cow;

use gpui_kit::prelude::*;
use gpui_kit::{Img, Pixels, img};
use kestrel_core::ServiceKind;

gpui_kit::assets::icon_assets!(
    pub LucideIcons,
    [
        Activity,
        ArrowLeft,
        ArrowRight,
        ArrowUp,
        Bot,
        Box,
        Boxes,
        Clock,
        Columns3,
        Contrast,
        Copy,
        Database,
        Download,
        Eye,
        FileBox,
        FileCode,
        FileSearch,
        HardDrive,
        Keyboard,
        KeyRound,
        Layers,
        ListOrdered,
        Lock,
        Link,
        Maximize2,
        Minimize2,
        Network,
        Pin,
        PinOff,
        Play,
        Plug,
        RefreshCw,
        Send,
        Server,
        Sparkles,
        SquarePen,
        SquareFunction,
        SquareTerminal,
        Table,
        Terminal,
        Trash,
        TriangleAlert,
        Undo2,
        Unplug,
        Upload,
        User,
        Users,
        Zap,
        ZoomIn,
        ZoomOut,
    ]
);

/// The custom Kestrel brand assets.
///
/// The mark is a full-colour SVG, so it is drawn with [`img`](gpui_kit::img) rather than
/// [`svg`](gpui_kit::svg): GPUI's `svg()` element renders a tinted alpha mask and would flatten
/// the cyan and amber facets into the theme colour.
pub mod brand {
    /// Asset path of the scalable Kestrel mark served by [`super::KestrelIcons`].
    pub const LOGO_PATH: &str = "icons/kestrel-logo.svg";

    /// Raw bytes of the Kestrel mark, shared by the asset source and tests.
    pub const LOGO_SVG: &[u8] = include_bytes!("../assets/kestrel-logo.svg");
}

/// Full-colour brand marks for the ten infrastructure services.
///
/// Like [`brand`], these are rasterised in colour with [`img`](gpui_kit::img), never through
/// [`svg`](gpui_kit::svg), which would tint the artwork as a monochrome mask.
pub mod services {
    /// Asset path of the PostgreSQL elephant.
    pub const POSTGRES_PATH: &str = "icons/services/postgres.svg";
    /// Asset path of the Microsoft SQL Server database cylinder.
    pub const MSSQL_PATH: &str = "icons/services/mssql.svg";
    /// Asset path of the MySQL and MariaDB cylinder, original artwork rather than a vendor logo.
    pub const MYSQL_PATH: &str = "icons/services/mysql.svg";
    /// Asset path of the ClickHouse analytics columns.
    pub const CLICKHOUSE_PATH: &str = "icons/services/clickhouse.svg";
    /// Asset path of the Redis stacked layers.
    pub const REDIS_PATH: &str = "icons/services/redis.svg";
    /// Asset path of the RabbitMQ rabbit badge.
    pub const RABBITMQ_PATH: &str = "icons/services/rabbitmq.svg";
    /// Asset path of the Kubernetes ship's wheel.
    pub const KUBERNETES_PATH: &str = "icons/services/kubernetes.svg";
    /// Asset path of the MinIO bird mark.
    pub const MINIO_PATH: &str = "icons/services/minio.svg";
    /// Asset path of the Jenkins butler badge.
    pub const JENKINS_PATH: &str = "icons/services/jenkins.svg";
    /// Asset path of the MongoDB green leaf.
    pub const MONGODB_PATH: &str = "icons/services/mongodb.svg";
    /// Asset path of the Elasticsearch bars.
    pub const ELASTICSEARCH_PATH: &str = "icons/services/elasticsearch.svg";

    /// Raw bytes of the PostgreSQL mark.
    pub const POSTGRES_SVG: &[u8] = include_bytes!("../assets/services/postgres.svg");
    /// Raw bytes of the Microsoft SQL Server mark.
    pub const MSSQL_SVG: &[u8] = include_bytes!("../assets/services/mssql.svg");
    /// Raw bytes of the MySQL and MariaDB mark.
    pub const MYSQL_SVG: &[u8] = include_bytes!("../assets/services/mysql.svg");
    /// Raw bytes of the ClickHouse mark.
    pub const CLICKHOUSE_SVG: &[u8] = include_bytes!("../assets/services/clickhouse.svg");
    /// Raw bytes of the Redis mark.
    pub const REDIS_SVG: &[u8] = include_bytes!("../assets/services/redis.svg");
    /// Raw bytes of the RabbitMQ mark.
    pub const RABBITMQ_SVG: &[u8] = include_bytes!("../assets/services/rabbitmq.svg");
    /// Raw bytes of the Kubernetes mark.
    pub const KUBERNETES_SVG: &[u8] = include_bytes!("../assets/services/kubernetes.svg");
    /// Raw bytes of the MinIO mark.
    pub const MINIO_SVG: &[u8] = include_bytes!("../assets/services/minio.svg");
    /// Raw bytes of the Jenkins mark.
    pub const JENKINS_SVG: &[u8] = include_bytes!("../assets/services/jenkins.svg");
    /// Raw bytes of the MongoDB mark.
    pub const MONGODB_SVG: &[u8] = include_bytes!("../assets/services/mongodb.svg");
    /// Raw bytes of the Elasticsearch mark.
    pub const ELASTICSEARCH_SVG: &[u8] = include_bytes!("../assets/services/elasticsearch.svg");

    /// Every service brand asset paired with its path, in [`ServiceKind::ALL`] order.
    pub const ALL: [(&str, &[u8]); 11] = [
        (POSTGRES_PATH, POSTGRES_SVG),
        (MSSQL_PATH, MSSQL_SVG),
        (MYSQL_PATH, MYSQL_SVG),
        (CLICKHOUSE_PATH, CLICKHOUSE_SVG),
        (KUBERNETES_PATH, KUBERNETES_SVG),
        (REDIS_PATH, REDIS_SVG),
        (RABBITMQ_PATH, RABBITMQ_SVG),
        (MINIO_PATH, MINIO_SVG),
        (JENKINS_PATH, JENKINS_SVG),
        (MONGODB_PATH, MONGODB_SVG),
        (ELASTICSEARCH_PATH, ELASTICSEARCH_SVG),
    ];
}

/// Asset source for Kestrel: the extra Lucide glyphs plus the brand mark.
///
/// Compose it over the default bundle with `gpui_kit::application().with_assets(...)`.
pub struct KestrelIcons;

impl gpui_kit::AssetSource for KestrelIcons {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if path == brand::LOGO_PATH {
            return Ok(Some(Cow::Borrowed(brand::LOGO_SVG)));
        }
        if let Some((_, svg)) = services::ALL.iter().find(|(service, _)| *service == path) {
            return Ok(Some(Cow::Borrowed(*svg)));
        }
        LucideIcons.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<gpui_kit::SharedString>> {
        let mut paths = LucideIcons.list(path)?;
        if brand::LOGO_PATH.starts_with(path) {
            paths.push(brand::LOGO_PATH.into());
        }
        for (service_path, _) in services::ALL {
            if service_path.starts_with(path) {
                paths.push(service_path.into());
            }
        }
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

/// The full Lucide catalog, re-exported under a short name for UI modules.
pub use gpui_kit::assets::IconName as Lucide;

/// Icon representing one infrastructure service kind as a monochrome Lucide glyph.
///
/// Surfaces that can paint full-colour artwork should use [`service_brand_icon`] instead.
pub fn service_icon(kind: ServiceKind) -> Lucide {
    match kind {
        ServiceKind::Postgres
        | ServiceKind::Mssql
        | ServiceKind::MySql
        | ServiceKind::ClickHouse
        | ServiceKind::MongoDb => Lucide::Database,
        ServiceKind::Kubernetes => Lucide::Server,
        ServiceKind::Redis => Lucide::Zap,
        ServiceKind::RabbitMq => Lucide::Network,
        ServiceKind::Minio => Lucide::HardDrive,
        ServiceKind::Jenkins => Lucide::Bot,
        ServiceKind::Elasticsearch => Lucide::Search,
    }
}

/// Asset path of the full-colour brand mark for `kind`, served by [`KestrelIcons`].
pub fn service_icon_path(kind: ServiceKind) -> &'static str {
    match kind {
        ServiceKind::Postgres => services::POSTGRES_PATH,
        ServiceKind::Mssql => services::MSSQL_PATH,
        ServiceKind::MySql => services::MYSQL_PATH,
        ServiceKind::ClickHouse => services::CLICKHOUSE_PATH,
        ServiceKind::Redis => services::REDIS_PATH,
        ServiceKind::RabbitMq => services::RABBITMQ_PATH,
        ServiceKind::Kubernetes => services::KUBERNETES_PATH,
        ServiceKind::Minio => services::MINIO_PATH,
        ServiceKind::Jenkins => services::JENKINS_PATH,
        ServiceKind::MongoDb => services::MONGODB_PATH,
        ServiceKind::Elasticsearch => services::ELASTICSEARCH_PATH,
    }
}

/// Full-colour brand mark of `kind`, sized to `size` square pixels.
pub fn service_brand_icon(kind: ServiceKind, size: Pixels) -> Img {
    img(service_icon_path(kind)).size(size).flex_shrink_0()
}

#[cfg(test)]
mod tests {
    use gpui_kit::AssetSource as _;
    use kestrel_core::ServiceKind;

    use super::{KestrelIcons, Lucide, service_icon_path};

    #[test]
    fn every_used_icon_is_embedded_in_assets() {
        let used = [
            Lucide::Activity,
            Lucide::ArrowLeft,
            Lucide::ArrowRight,
            Lucide::ArrowUp,
            Lucide::Bot,
            Lucide::Box,
            Lucide::Boxes,
            Lucide::Check,
            Lucide::ChevronDown,
            Lucide::ChevronLeft,
            Lucide::ChevronRight,
            Lucide::Clock,
            Lucide::Close,
            Lucide::Columns3,
            Lucide::Copy,
            Lucide::Database,
            Lucide::Download,
            Lucide::Eye,
            Lucide::File,
            Lucide::FileBox,
            Lucide::FileCode,
            Lucide::FileSearch,
            Lucide::Folder,
            Lucide::HardDrive,
            Lucide::Info,
            Lucide::Keyboard,
            Lucide::KeyRound,
            Lucide::Layers,
            Lucide::Link,
            Lucide::ListOrdered,
            Lucide::Lock,
            Lucide::Maximize2,
            Lucide::Minimize2,
            Lucide::Moon,
            Lucide::Network,
            Lucide::PanelLeft,
            Lucide::PanelLeftOpen,
            Lucide::Pin,
            Lucide::PinOff,
            Lucide::Play,
            Lucide::Plug,
            Lucide::Plus,
            Lucide::RefreshCw,
            Lucide::Search,
            Lucide::Send,
            Lucide::Server,
            Lucide::Sparkles,
            Lucide::Square,
            Lucide::SquareFunction,
            Lucide::SquarePen,
            Lucide::SquareTerminal,
            Lucide::Sun,
            Lucide::Table,
            Lucide::Terminal,
            Lucide::Trash,
            Lucide::TriangleAlert,
            Lucide::Undo2,
            Lucide::Unplug,
            Lucide::Upload,
            Lucide::User,
            Lucide::Users,
            Lucide::Zap,
            Lucide::ZoomIn,
            Lucide::ZoomOut,
        ];

        for icon in used {
            let path = icon.path();
            let found = KestrelIcons
                .load(path.as_ref())
                .ok()
                .flatten()
                .or_else(|| gpui_kit::assets::Assets.load(path.as_ref()).ok().flatten());
            assert!(
                found.is_some(),
                "icon `{path}` is not embedded in KestrelIcons or gpui_kit::assets::Assets"
            );
        }
    }

    #[test]
    fn every_service_kind_has_a_valid_brand_svg() {
        for kind in ServiceKind::ALL {
            let path = service_icon_path(kind);
            let bytes = KestrelIcons
                .load(path)
                .unwrap_or_else(|error| panic!("failed to load `{path}`: {error}"))
                .unwrap_or_else(|| panic!("`{path}` is not embedded in KestrelIcons"));
            assert!(!bytes.is_empty(), "`{path}` is empty");
            let svg = std::str::from_utf8(&bytes)
                .unwrap_or_else(|error| panic!("`{path}` is not UTF-8: {error}"));
            assert!(
                svg.trim_start().starts_with("<svg"),
                "`{path}` does not start with an <svg> root"
            );
            assert!(
                svg.contains("xmlns=\"http://www.w3.org/2000/svg\""),
                "`{path}` is missing the SVG namespace"
            );
            assert!(svg.contains("viewBox="), "`{path}` is missing a viewBox");
            for forbidden in ["<style", "<filter", "<text", "class=", "href="] {
                assert!(
                    !svg.contains(forbidden),
                    "`{path}` contains unsupported markup `{forbidden}`"
                );
            }
        }
    }

    #[test]
    fn service_asset_listing_returns_all_service_paths() {
        let listed: Vec<String> = KestrelIcons
            .list("icons/services/")
            .expect("listing service assets succeeds")
            .iter()
            .map(ToString::to_string)
            .collect();
        let mut expected: Vec<String> = ServiceKind::ALL
            .iter()
            .map(|kind| service_icon_path(*kind).to_string())
            .collect();
        expected.sort();
        assert_eq!(listed, expected);
    }
}
