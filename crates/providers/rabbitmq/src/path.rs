//! RabbitMQ management API paths and segment encoding.
//!
//! Virtual host names are arbitrary strings (`/` is the default vhost) and queue/exchange names
//! may contain slashes, so every dynamic path segment is percent-encoded with
//! [`kestrel_provider_http::encode_segment`] before it reaches the management API.

use kestrel_provider_http::encode_segment;

/// RabbitMQ's default exchange. Publishing with an empty exchange name is routed through it.
pub const DEFAULT_EXCHANGE: &str = "amq.default";

/// Columns requested from `/api/queues`, keeping the response small.
const QUEUE_COLUMNS: &str =
    "name,vhost,state,type,durable,messages_ready,messages_unacknowledged,consumers,message_stats";

/// `GET /api/overview`.
pub const OVERVIEW: &str = "/api/overview";

/// `GET /api/vhosts`.
pub const VHOSTS: &str = "/api/vhosts";

/// `GET /api/vhosts/{vhost}`.
pub fn vhost(vhost: &str) -> String {
    format!("/api/vhosts/{}", encode_segment(vhost))
}

/// `GET /api/queues/{vhost}?columns=...`.
pub fn queues(vhost: &str) -> String {
    format!(
        "/api/queues/{}?columns={QUEUE_COLUMNS}",
        encode_segment(vhost)
    )
}

/// `GET /api/exchanges/{vhost}`.
pub fn exchanges(vhost: &str) -> String {
    format!("/api/exchanges/{}", encode_segment(vhost))
}

/// `GET /api/queues/{vhost}/{queue}`.
pub fn queue_details(vhost: &str, queue: &str) -> String {
    format!(
        "/api/queues/{}/{}",
        encode_segment(vhost),
        encode_segment(queue)
    )
}

/// `GET /api/queues/{vhost}/{queue}/bindings`.
pub fn queue_bindings(vhost: &str, queue: &str) -> String {
    format!(
        "/api/queues/{}/{}/bindings",
        encode_segment(vhost),
        encode_segment(queue)
    )
}

/// `POST /api/queues/{vhost}/{queue}/get`.
pub fn queue_messages(vhost: &str, queue: &str) -> String {
    format!(
        "/api/queues/{}/{}/get",
        encode_segment(vhost),
        encode_segment(queue)
    )
}

/// `POST /api/exchanges/{vhost}/{exchange}/publish`.
pub fn publish(vhost: &str, exchange: &str) -> String {
    format!(
        "/api/exchanges/{}/{}/publish",
        encode_segment(vhost),
        encode_segment(exchange)
    )
}

/// Maps an empty exchange name to the default exchange.
pub fn exchange_name(exchange: &str) -> &str {
    if exchange.trim().is_empty() {
        DEFAULT_EXCHANGE
    } else {
        exchange
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_vhost_is_percent_encoded() {
        assert_eq!(
            queues("/"),
            "/api/queues/%2F?columns=name,vhost,state,type,durable,messages_ready,messages_unacknowledged,consumers,message_stats"
        );
        assert_eq!(exchanges("/"), "/api/exchanges/%2F");
        assert_eq!(vhost("/"), "/api/vhosts/%2F");
    }

    #[test]
    fn queue_and_exchange_names_are_encoded() {
        assert_eq!(
            queue_messages("/", "jobs/high"),
            "/api/queues/%2F/jobs%2Fhigh/get"
        );
        assert_eq!(
            publish("team a", "exchange#1"),
            "/api/exchanges/team%20a/exchange%231/publish"
        );
    }

    #[test]
    fn queue_detail_and_binding_paths_are_encoded() {
        assert_eq!(queue_details("/", "jobs"), "/api/queues/%2F/jobs");
        assert_eq!(
            queue_details("prod/main", "orders/high"),
            "/api/queues/prod%2Fmain/orders%2Fhigh"
        );
        assert_eq!(queue_bindings("/", "jobs"), "/api/queues/%2F/jobs/bindings");
    }

    #[test]
    fn named_vhosts_are_encoded() {
        assert_eq!(
            queues("prod/main"),
            "/api/queues/prod%2Fmain?columns=name,vhost,state,type,durable,messages_ready,messages_unacknowledged,consumers,message_stats"
        );
    }

    #[test]
    fn empty_exchange_maps_to_the_default_exchange() {
        assert_eq!(exchange_name(""), DEFAULT_EXCHANGE);
        assert_eq!(exchange_name("   "), DEFAULT_EXCHANGE);
        assert_eq!(exchange_name("amq.direct"), "amq.direct");
        assert_eq!(
            publish("/", exchange_name("")),
            "/api/exchanges/%2F/amq.default/publish"
        );
    }
}
