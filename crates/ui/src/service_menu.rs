//! Shared grouped service picker used by every "new connection" entry point.
//!
//! The explorer's `+ → Data Source` menu, the title bar's `+ New` menu, the collapsed rail's
//! `+`, and the keyboard service picker all read the same groups, order, labels and icons so
//! the services never drift between surfaces.

use std::rc::Rc;

use gpui_kit::component::h_flex;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::ServiceKind;

use crate::icons::{Lucide, service_brand_icon};

type ServicePickHandler = dyn Fn(ServiceKind, &mut Window, &mut App);
type MenuAction = Rc<dyn Fn(&mut Window, &mut App)>;

/// Service groups in menu order: label followed by the kinds it contains.
pub const SERVICE_GROUPS: [(&str, &[ServiceKind]); 3] = [
    (
        "Databases",
        &[
            ServiceKind::Postgres,
            ServiceKind::Mssql,
            ServiceKind::MySql,
            ServiceKind::MongoDb,
            ServiceKind::Elasticsearch,
        ],
    ),
    (
        "Messaging & Cache",
        &[
            ServiceKind::Redis,
            ServiceKind::RabbitMq,
            ServiceKind::Kafka,
        ],
    ),
    (
        "Storage & Platform",
        &[
            ServiceKind::Minio,
            ServiceKind::Kubernetes,
            ServiceKind::Jenkins,
        ],
    ),
];

/// Every pickable service in group order.
pub fn service_kinds() -> impl Iterator<Item = ServiceKind> {
    SERVICE_GROUPS
        .iter()
        .flat_map(|(_, kinds)| kinds.iter().copied())
}

/// Appends the grouped service items to `menu`, invoking `on_pick` when a service is chosen.
pub fn service_menu(
    mut menu: PopupMenu,
    on_pick: impl Fn(ServiceKind, &mut Window, &mut App) + 'static,
) -> PopupMenu {
    let on_pick: Rc<ServicePickHandler> = Rc::new(on_pick);
    for (index, (group, kinds)) in SERVICE_GROUPS.iter().enumerate() {
        if index > 0 {
            menu = menu.separator();
        }
        menu = menu.label(*group);
        for &kind in *kinds {
            let on_pick = on_pick.clone();
            menu = menu.item(
                PopupMenuItem::element(move |_window, _cx| {
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(service_brand_icon(kind, px(16.)))
                        .child(div().flex_1().min_w_0().truncate().child(kind.label()))
                })
                .accessibility_label(kind.label())
                .on_click(move |_, window, cx| on_pick(kind, window, cx)),
            );
        }
    }
    menu
}

/// Appends the grouped service items plus DBeaver and DataGrip import actions to `menu`.
pub fn service_menu_with_import(
    menu: PopupMenu,
    on_pick: impl Fn(ServiceKind, &mut Window, &mut App) + 'static,
    on_import_dbeaver: impl Fn(&mut Window, &mut App) + 'static,
    on_import_datagrip: impl Fn(&mut Window, &mut App) + 'static,
) -> PopupMenu {
    let on_import_dbeaver: MenuAction = Rc::new(on_import_dbeaver);
    let on_import_datagrip: MenuAction = Rc::new(on_import_datagrip);
    service_menu(menu, on_pick)
        .separator()
        .item(
            PopupMenuItem::new("Import from DBeaver…")
                .icon(Lucide::Download)
                .on_click(move |_, window, cx| on_import_dbeaver(window, cx)),
        )
        .item(
            PopupMenuItem::new("Import from DataGrip…")
                .icon(Lucide::Download)
                .on_click(move |_, window, cx| on_import_datagrip(window, cx)),
        )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use kestrel_core::ServiceKind;

    use super::{SERVICE_GROUPS, service_kinds};

    #[test]
    fn groups_cover_every_service_exactly_once() {
        let listed: Vec<ServiceKind> = service_kinds().collect();
        let unique: HashSet<ServiceKind> = listed.iter().copied().collect();
        assert_eq!(listed.len(), ServiceKind::ALL.len());
        assert_eq!(unique.len(), ServiceKind::ALL.len());
        for kind in ServiceKind::ALL {
            assert!(unique.contains(&kind), "{kind:?} is missing");
        }
    }

    #[test]
    fn groups_use_the_expected_order() {
        let labels: Vec<&str> = SERVICE_GROUPS.iter().map(|(label, _)| *label).collect();
        assert_eq!(
            labels,
            vec!["Databases", "Messaging & Cache", "Storage & Platform"]
        );
        assert_eq!(
            SERVICE_GROUPS[0].1,
            &[
                ServiceKind::Postgres,
                ServiceKind::Mssql,
                ServiceKind::MySql,
                ServiceKind::MongoDb,
                ServiceKind::Elasticsearch
            ]
        );
        assert_eq!(
            SERVICE_GROUPS[1].1,
            &[
                ServiceKind::Redis,
                ServiceKind::RabbitMq,
                ServiceKind::Kafka
            ]
        );
        assert_eq!(
            SERVICE_GROUPS[2].1,
            &[
                ServiceKind::Minio,
                ServiceKind::Kubernetes,
                ServiceKind::Jenkins
            ]
        );
    }
}
