//! Authenticated GameStream host metadata and application catalog.
//! Public bootstrap discovery and launch orchestration are separate boundaries.

use std::{fmt::Write, net::SocketAddr, num::NonZeroU16};

use crate::{
    http::HttpRequest,
    moonlight_launch_broker::MoonlightLaunchBroker,
    moonlight_pairing_http::{PairingEndpointRequest, PairingEndpointResponse},
    tls_http::{HttpResponse, HttpStatus, PairedTlsHttpListener, TlsHttpError},
};

const MAX_APPS: usize = 32;
const MAX_LABEL_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppId(i32);

impl AppId {
    pub fn new(value: i32) -> Option<Self> {
        (value > 0).then_some(Self(value))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryApp {
    pub id: AppId,
    pub title: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryConfigError {
    InvalidHostId,
    InvalidHostname,
    InvalidAppTitle,
    TooManyApps,
    DuplicateAppId,
}

impl std::fmt::Display for DiscoveryConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidHostId => "host UUID must not be nil",
            Self::InvalidHostname => "host name must be nonempty, bounded XML text",
            Self::InvalidAppTitle => "application title must be nonempty, bounded XML text",
            Self::TooManyApps => "application catalog exceeds its maximum size",
            Self::DuplicateAppId => "application catalog contains a duplicate ID",
        })
    }
}

impl std::error::Error for DiscoveryConfigError {}

/// The worker supplies a stable host UUID and its actual application catalog.
/// Names and IDs are immutable for the lifetime of this routing configuration.
pub struct MoonlightDiscovery {
    host_id: u128,
    hostname: String,
    apps: Vec<DiscoveryApp>,
    phrase_pairing: bool,
}

impl MoonlightDiscovery {
    pub fn new(
        host_id: u128,
        hostname: String,
        apps: Vec<DiscoveryApp>,
    ) -> Result<Self, DiscoveryConfigError> {
        if host_id == 0 {
            return Err(DiscoveryConfigError::InvalidHostId);
        }
        if !valid_label(&hostname) {
            return Err(DiscoveryConfigError::InvalidHostname);
        }
        if apps.len() > MAX_APPS {
            return Err(DiscoveryConfigError::TooManyApps);
        }
        for (index, app) in apps.iter().enumerate() {
            if !valid_label(&app.title) {
                return Err(DiscoveryConfigError::InvalidAppTitle);
            }
            if apps[..index].iter().any(|other| other.id == app.id) {
                return Err(DiscoveryConfigError::DuplicateAppId);
            }
        }
        Ok(Self { host_id, hostname, apps, phrase_pairing: false })
    }

    pub fn with_phrase_pairing(mut self) -> Self {
        self.phrase_pairing = true;
        self
    }

    /// Serve the actual discovery routes over the existing paired TLS listener.
    /// Read active app state after authentication, not when waiting in accept().
    pub fn serve_once(
        &self,
        listener: &PairedTlsHttpListener,
        active_app: impl FnOnce() -> Option<AppId>,
    ) -> Result<SocketAddr, TlsHttpError> {
        let https_port = NonZeroU16::new(listener.local_addr()?.port())
            .ok_or_else(|| std::io::Error::other("paired listener has no bound port"))?;
        listener.serve_once(|request, _, _| self.route(request, https_port, active_app))
    }

    /// Opt into Rust launch ingress on a worker that also drives the broker.
    pub fn serve_with_launch_once(
        &self,
        listener: &PairedTlsHttpListener,
        broker: &MoonlightLaunchBroker,
        active_app: impl FnOnce() -> Option<AppId>,
    ) -> Result<SocketAddr, TlsHttpError> {
        let https_port = NonZeroU16::new(listener.local_addr()?.port())
            .ok_or_else(|| std::io::Error::other("paired listener has no bound port"))?;
        listener.serve_once(|request, client, peer| {
            if request.path == "/launch" {
                broker.launch(request, client, peer, self)
            } else {
                self.route(request, https_port, active_app)
            }
        })
    }

    pub(crate) fn contains_app(&self, id: AppId) -> bool {
        self.apps.iter().any(|app| app.id == id)
    }

    pub(crate) fn public_server_info(&self, request: HttpRequest, https_port: NonZeroU16) -> HttpResponse {
        if request.query_parameters().is_err() {
            return HttpResponse::xml(HttpStatus::BadRequest, "<root status_code=\"400\"/>");
        }
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><root status_code=\"200\">");
        // Plain HTTP does not determine paired status or expose another client's active app.
        self.write_server_info(&mut xml, https_port, false, None);
        xml.push_str("</root>");
        HttpResponse::xml(HttpStatus::Ok, xml.into_bytes())
    }

    fn write_server_info(
        &self, xml: &mut String, https_port: NonZeroU16, paired: bool, active_app: Option<AppId>,
    ) {
        element(xml, "hostname", &self.hostname);
        let id = self.host_id;
        let uuid = format!(
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            id >> 96, (id >> 80) & 0xffff, (id >> 64) & 0xffff, (id >> 48) & 0xffff,
            id & 0xffff_ffff_ffff,
        );
        element(xml, "uniqueid", &uuid);
        // GameStream wire compatibility versions, not the Aphelion release number.
        element(xml, "appversion", "7.1.431.-1");
        element(xml, "GfeVersion", "3.23.0.74");
        element(xml, "HttpsPort", &https_port.to_string());
        element(xml, "mac", "00:00:00:00:00:00");
        if self.phrase_pairing { element(xml, "syzygy_phrase_version", "2"); }
        element(xml, "PairStatus", if paired { "1" } else { "0" });
        element(xml, "ServerCodecModeSupport", "1"); // H.264 only.
        let current = active_app.map_or(0, |app| app.0);
        element(xml, "currentgame", &current.to_string());
        let state = if current == 0 { "APHELION_SERVER_FREE" } else { "APHELION_SERVER_BUSY" };
        element(xml, "state", state);
    }

    fn route(
        &self,
        request: HttpRequest,
        https_port: NonZeroU16,
        active_app: impl FnOnce() -> Option<AppId>,
    ) -> HttpResponse {
        if request.path == "/pair" {
            let confirmation = request.query.as_deref()
                .and_then(|query| PairingEndpointRequest::parse_query(query).ok())
                .is_some_and(|pair| pair.is_pair_confirmation());
            return if confirmation {
                HttpResponse::xml(HttpStatus::Ok, PairingEndpointResponse::pair_confirmation(true).xml)
            } else {
                HttpResponse::xml(HttpStatus::BadRequest, "<root status_code=\"400\"><paired>0</paired></root>")
            };
        }
        if !matches!(request.path.as_str(), "/serverinfo" | "/applist") {
            return HttpResponse::xml(HttpStatus::NotFound, "<root status_code=\"404\"/>");
        }
        if request.query_parameters().is_err() {
            return HttpResponse::xml(HttpStatus::BadRequest, "<root status_code=\"400\"/>");
        }

        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><root status_code=\"200\">");
        if request.path == "/serverinfo" {
            self.write_server_info(&mut xml, https_port, true, active_app());
        } else {
            for app in &self.apps {
                xml.push_str("<App>");
                element(&mut xml, "AppTitle", &app.title);
                element(&mut xml, "ID", &app.id.0.to_string());
                element(&mut xml, "IsHdrSupported", "0");
                xml.push_str("</App>");
            }
        }
        xml.push_str("</root>");
        HttpResponse::xml(HttpStatus::Ok, xml.into_bytes())
    }
}

fn valid_label(label: &str) -> bool {
    !label.trim().is_empty()
        && label.len() <= MAX_LABEL_BYTES
        && label.chars().all(|ch| matches!(ch, '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}'))
}

fn element(xml: &mut String, tag: &str, value: &str) {
    let _ = write!(xml, "<{tag}>");
    for ch in value.chars() {
        match ch {
            '&' => xml.push_str("&amp;"),
            '<' => xml.push_str("&lt;"),
            '>' => xml.push_str("&gt;"),
            '"' => xml.push_str("&quot;"),
            '\'' => xml.push_str("&apos;"),
            _ => xml.push(ch),
        }
    }
    let _ = write!(xml, "</{tag}>");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpRequestDecoder;

    fn request(target: &str) -> HttpRequest {
        let raw = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        HttpRequestDecoder::new().push(raw.as_bytes()).unwrap().unwrap()
    }

    #[test]
    fn reports_dynamic_host_state_without_trusting_query_claims() {
        let id = AppId::new(19).unwrap();
        let discovery = MoonlightDiscovery::new(
            0x12345678_9abc_4def_8123_456789abcdef, "Studio & Media".into(), vec![],
        ).unwrap();
        let port = NonZeroU16::new(44443).unwrap();
        let response = discovery.route(request("/serverinfo?uniqueid=claimed-id"), port, || Some(id));
        assert_eq!(response.status, HttpStatus::Ok);
        let xml = String::from_utf8(response.body).unwrap();
        assert!(xml.contains("<hostname>Studio &amp; Media</hostname>"));
        assert!(xml.contains("<uniqueid>12345678-9abc-4def-8123-456789abcdef</uniqueid>"));
        assert!(xml.contains("<HttpsPort>44443</HttpsPort>"));
        assert!(xml.contains("<PairStatus>1</PairStatus><ServerCodecModeSupport>1</ServerCodecModeSupport>"));
        assert!(xml.contains("<currentgame>19</currentgame><state>APHELION_SERVER_BUSY</state>"));
        assert!(!xml.contains("claimed-id"));

        let idle = discovery.route(request("/serverinfo"), port, || None);
        assert!(String::from_utf8(idle.body).unwrap().contains(
            "<currentgame>0</currentgame><state>APHELION_SERVER_FREE</state>",
        ));
        assert_eq!(discovery.route(request("/serverinfo?uniqueid=one&uniqueid=two"), port, || None).status, HttpStatus::BadRequest);
        assert_eq!(discovery.route(request("/launch"), port, || None).status, HttpStatus::NotFound);
    }

    #[test]
    fn validates_unique_positive_ids_and_bounds_the_encoded_catalog() {
        assert_eq!(AppId::new(0), None);
        assert_eq!(AppId::new(-1), None);
        let app = DiscoveryApp { id: AppId::new(1).unwrap(), title: "Desktop".into() };
        assert_eq!(MoonlightDiscovery::new(0, "Host".into(), vec![]).err(), Some(DiscoveryConfigError::InvalidHostId));
        assert_eq!(MoonlightDiscovery::new(1, "Bad\u{0001}".into(), vec![]).err(), Some(DiscoveryConfigError::InvalidHostname));
        assert_eq!(MoonlightDiscovery::new(1, "Host".into(), vec![app.clone(), app.clone()]).err(), Some(DiscoveryConfigError::DuplicateAppId));
        assert_eq!(MoonlightDiscovery::new(1, "Host".into(), vec![app; MAX_APPS + 1]).err(), Some(DiscoveryConfigError::TooManyApps));
        let apps = (1..=MAX_APPS).map(|index| DiscoveryApp {
            id: AppId::new(index as i32).unwrap(), title: "\"".repeat(MAX_LABEL_BYTES),
        }).collect();
        let discovery = MoonlightDiscovery::new(1, "Host".into(), apps).unwrap();
        let response = discovery.route(request("/applist"), NonZeroU16::MIN, || panic!("catalog does not read active state"));
        let xml = std::str::from_utf8(&response.body).unwrap();
        assert_eq!(xml.matches("<App>").count(), MAX_APPS);
        assert!(xml.contains("&quot;"));
        assert!(response.encode().is_ok());
    }
}
