use livekit::{
    RoomOptions,
    webrtc::peer_connection_factory::{IceServer, IceTransportsType},
};
use serde::Deserialize;
use std::time::Duration;

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Route {
    #[default]
    Auto,
    Relay,
}

#[derive(Deserialize)]
pub struct CloudflareTurnServer {
    urls: Vec<String>,
    username: String,
    credential: String,
}

pub fn cloudflare_options(servers: Vec<CloudflareTurnServer>) -> Option<RoomOptions> {
    if servers.is_empty() {
        return None;
    }
    let mut options = options(Route::Relay);
    options.rtc_config.ice_servers = servers
        .into_iter()
        .map(|server| IceServer {
            urls: server.urls,
            username: server.username,
            password: server.credential,
        })
        .collect();
    Some(options)
}

pub fn options(route: Route) -> RoomOptions {
    let mut options = RoomOptions::default();
    options.auto_subscribe = false;
    options.join_retries = 0;
    options.connect_timeout = Duration::from_secs(10);
    if route == Route::Relay {
        options.rtc_config.ice_transport_type = IceTransportsType::Relay;
    }
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloudflare_options_force_relay_and_replace_advertised_ice_servers() {
        assert!(cloudflare_options(Vec::new()).is_none());
        let url = "turn:turn.cloudflare.com:3478?transport=udp";
        let relay = cloudflare_options(vec![CloudflareTurnServer {
            urls: vec![url.into()],
            username: "fixture-user".into(),
            credential: "fixture-password".into(),
        }])
        .unwrap();
        assert!(matches!(
            relay.rtc_config.ice_transport_type,
            IceTransportsType::Relay
        ));
        assert!(!relay.auto_subscribe);
        assert_eq!(relay.rtc_config.ice_servers.len(), 1);
        assert_eq!(relay.rtc_config.ice_servers[0].urls, [url]);
        assert!(options(Route::Auto).rtc_config.ice_servers.is_empty());
    }
}
