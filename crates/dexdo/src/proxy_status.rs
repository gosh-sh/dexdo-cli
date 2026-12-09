//! RFC 9209 error provenance, shared by the two forwarding hops.
use axum::response::Response;
use dexdo_proto::Header;
use std::error::Error;
use tonic::Status;

pub(crate) const NAME: &str = "proxy-status";

/// Keep whole field values (including quoted commas), in wire order, then append this hop.
fn append<'a>(values: impl Iterator<Item = &'a str>, member: &'a str) -> String {
    values
        .filter(|value| !value.trim().is_empty())
        .chain(std::iter::once(member))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn seller_error(mut status: Status, error: &str) -> Status {
    status.metadata_mut().insert(
        NAME,
        format!("dexdo-seller; error={error}")
            .parse()
            .expect("static RFC error token"),
    );
    status
}

/// The gateway's own refusals. Already annotated provider failures keep their original cause.
pub(crate) fn seller_local_error(status: Status) -> Status {
    if status.metadata().contains_key(NAME) {
        return status;
    }
    let error = match status.code() {
        tonic::Code::InvalidArgument => "http_request_error",
        tonic::Code::Unauthenticated
        | tonic::Code::PermissionDenied
        | tonic::Code::FailedPrecondition => "http_request_denied",
        tonic::Code::ResourceExhausted => "connection_limit_reached",
        _ => "proxy_internal_error",
    };
    seller_error(status, error)
}

pub(crate) fn seller_http_headers(headers: &mut Vec<Header>, status: u16) {
    let value = append(
        headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(NAME))
            .filter_map(|h| std::str::from_utf8(&h.value).ok()),
        &format!("dexdo-seller; received-status={status}"),
    );
    headers.retain(|h| !h.name.eq_ignore_ascii_case(NAME));
    headers.push(Header {
        name: NAME.into(),
        value: value.into_bytes(),
    });
}

/// Preserve lower-hop records when this seller generated a failure after receiving headers.
pub(crate) fn seller_http_error(mut status: Status, headers: &[Header]) -> Status {
    let member = status
        .metadata()
        .get(NAME)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("dexdo-seller");
    let value = append(
        headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(NAME))
            .filter_map(|h| std::str::from_utf8(&h.value).ok()),
        member,
    );
    if let Ok(value) = value.parse() {
        status.metadata_mut().insert(NAME, value);
    }
    status
}

pub(crate) fn buyer_error(response: Response, error: &str) -> Response {
    buyer_http_error(response, &[], error)
}

pub(crate) fn buyer_http_error(response: Response, headers: &[Header], error: &str) -> Response {
    buyer_http_record(response, headers, &format!("dexdo-buyer; error={error}"))
}

pub(crate) fn buyer_grpc(response: Response, status: &Status) -> Response {
    buyer_grpc_with_headers(response, status, &[])
}

pub(crate) fn buyer_grpc_with_headers(
    mut response: Response,
    status: &Status,
    headers: &[Header],
) -> Response {
    let mut values: Vec<_> = status
        .metadata()
        .get_all(NAME)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    let member = if values.is_empty() && status.source().is_some() {
        let error = match transport_error(status, "connection_timeout") {
            "destination_unavailable" => "connection_terminated",
            error => error,
        };
        format!("dexdo-buyer; error={error}")
    } else {
        "dexdo-buyer".to_string()
    };
    if values.is_empty() {
        values.extend(
            headers
                .iter()
                .filter(|h| h.name.eq_ignore_ascii_case(NAME))
                .filter_map(|h| std::str::from_utf8(&h.value).ok()),
        );
    }
    if let Ok(value) = append(values.into_iter(), &member).parse() {
        response.headers_mut().insert(NAME, value);
    }
    response
}

pub(crate) fn buyer_http(response: Response, headers: &[Header]) -> Response {
    buyer_http_record(response, headers, "dexdo-buyer")
}

fn buyer_http_record(mut response: Response, headers: &[Header], member: &str) -> Response {
    let value = append(
        headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(NAME))
            .filter_map(|h| std::str::from_utf8(&h.value).ok()),
        member,
    );
    if let Ok(value) = value.parse() {
        response.headers_mut().insert(NAME, value);
    }
    response
}

/// Read the preserved transport causes, before their human diagnostics are rendered.
pub(crate) fn transport_error(
    mut cause: &(dyn Error + 'static),
    timeout: &'static str,
) -> &'static str {
    let mut result = "destination_unavailable";
    loop {
        if let Some(tls) = cause.downcast_ref::<tokio_rustls::rustls::Error>() {
            return match tls {
                tokio_rustls::rustls::Error::InvalidCertificate(_)
                | tokio_rustls::rustls::Error::NoCertificatesPresented => "tls_certificate_error",
                tokio_rustls::rustls::Error::AlertReceived(_) => "tls_alert_received",
                _ => "tls_protocol_error",
            };
        }
        if cause.is::<tokio::time::error::Elapsed>() {
            result = timeout;
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            result = match io.kind() {
                std::io::ErrorKind::ConnectionRefused => "connection_refused",
                std::io::ErrorKind::TimedOut => timeout,
                std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::BrokenPipe => "connection_terminated",
                _ => result,
            };
        }
        // hyper-util's resolver wraps getaddrinfo in a private ConnectError with this label.
        if cause.to_string() == "dns error" {
            return "dns_error";
        }
        let next = cause
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.get_ref().map(|inner| inner as &(dyn Error + 'static)))
            .or_else(|| cause.source());
        let Some(next) = next else {
            return result;
        };
        cause = next;
    }
}

#[cfg(test)]
mod proxy_status_2303_tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn gateway_refusal_types_and_existing_metadata_survive() {
        for (status, error) in [
            (Status::invalid_argument("request"), "http_request_error"),
            (Status::unauthenticated("signature"), "http_request_denied"),
            (
                Status::failed_precondition("deal paused or unregistered"),
                "http_request_denied",
            ),
            (
                Status::resource_exhausted("capacity"),
                "connection_limit_reached",
            ),
            (Status::unavailable("storage"), "proxy_internal_error"),
            (Status::internal("internal"), "proxy_internal_error"),
        ] {
            let code = status.code();
            let status = seller_local_error(status);
            assert_eq!(status.code(), code);
            assert_eq!(
                status.metadata().get(NAME).unwrap().to_str().unwrap(),
                format!("dexdo-seller; error={error}")
            );
            let response = buyer_grpc(Response::default(), &status);
            assert_eq!(
                response.headers()[NAME],
                format!("dexdo-seller; error={error}, dexdo-buyer")
            );
        }
        let status = seller_error(
            Status::resource_exhausted("provider body"),
            "http_response_body_size",
        );
        assert_eq!(
            seller_local_error(status)
                .metadata()
                .get(NAME)
                .unwrap()
                .to_str()
                .unwrap(),
            "dexdo-seller; error=http_response_body_size"
        );
    }

    #[test]
    fn older_seller_has_only_a_buyer_relay_record() {
        let response = buyer_grpc(Response::default(), &Status::unavailable("legacy"));
        assert_eq!(response.headers()[NAME], "dexdo-buyer");
    }

    #[test]
    fn repeated_grpc_fields_and_quoted_commas_keep_their_order() {
        let mut status = Status::unavailable("provider");
        status
            .metadata_mut()
            .append(NAME, "edge; details=\"first, second\"".parse().unwrap());
        status
            .metadata_mut()
            .append(NAME, "dexdo-seller; received-status=502".parse().unwrap());
        let response = buyer_grpc(Response::default(), &status);
        assert_eq!(
            response.headers()[NAME],
            "edge; details=\"first, second\", dexdo-seller; received-status=502, dexdo-buyer"
        );
    }

    #[test]
    fn transport_causes_do_not_depend_on_diagnostic_prose() {
        use std::io::{Error as Io, ErrorKind};
        for (cause, expected) in [
            (
                Io::new(ErrorKind::ConnectionRefused, "timeout"),
                "connection_refused",
            ),
            (
                Io::new(ErrorKind::TimedOut, "refused"),
                "connection_timeout",
            ),
            (
                Io::new(ErrorKind::ConnectionReset, "certificate"),
                "connection_terminated",
            ),
        ] {
            assert_eq!(transport_error(&cause, "connection_timeout"), expected);
        }
        #[derive(Debug)]
        struct ResolverFailure;
        impl std::fmt::Display for ResolverFailure {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("dns error")
            }
        }
        impl std::error::Error for ResolverFailure {}
        assert_eq!(
            transport_error(&ResolverFailure, "connection_timeout"),
            "dns_error"
        );
        let tls = Io::other(tokio_rustls::rustls::Error::InvalidCertificate(
            tokio_rustls::rustls::CertificateError::ApplicationVerificationFailure,
        ));
        assert_eq!(
            transport_error(&tls, "connection_timeout"),
            "tls_certificate_error"
        );
        let tls = Io::other(tokio_rustls::rustls::Error::AlertReceived(
            tokio_rustls::rustls::AlertDescription::HandshakeFailure,
        ));
        assert_eq!(
            transport_error(&tls, "connection_timeout"),
            "tls_alert_received"
        );
        let tls = Io::other(tokio_rustls::rustls::Error::General("bad protocol".into()));
        assert_eq!(
            transport_error(&tls, "connection_timeout"),
            "tls_protocol_error"
        );
        assert_eq!(
            transport_error(
                &Io::new(ErrorKind::TimedOut, "read"),
                "connection_read_timeout"
            ),
            "connection_read_timeout"
        );
    }

    proptest! {
        #[test]
        fn every_lower_hop_precedes_seller_and_buyer(names in prop::collection::vec("[a-z][a-z0-9]{0,15}", 0..12)) {
            let mut headers: Vec<_> = names.iter().map(|name| Header {name: NAME.into(), value: name.as_bytes().to_vec()}).collect();
            seller_http_headers(&mut headers, 429);
            let expected = names.iter().map(String::as_str).chain(std::iter::once("dexdo-seller; received-status=429")).collect::<Vec<_>>().join(", ");
            prop_assert_eq!(std::str::from_utf8(&headers[0].value).unwrap(), expected.as_str());
            let response = buyer_http(Response::default(), &headers);
            prop_assert_eq!(response.headers()[NAME].to_str().unwrap(), format!("{expected}, dexdo-buyer"));
        }
    }
}
