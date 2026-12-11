//! Notifications (webhooks, W4): the check of an address when it is set, and
//! the poster that the sender of `openseat-deploy` uses. Both go through one
//! `Outbound` client made with its own lists (`notifications.*`), so that a
//! host an operator allowed for integrations is not thereby allowed here.

use openseat_deploy::NotifyAddress;
use openseat_integrations::http::Url;
use openseat_integrations::http::{Outbound, PostError};
use openseat_types::config::HubConfig;
use openseat_types::ports::{NotifyAnswer, NotifyPost, NotifyPoster, PortFuture};
use openseat_types::{Error, ErrorCode};
use std::net::IpAddr;
use std::sync::Arc;

/// The longest address a notification may have.
pub const MAX_ADDRESS: usize = 2000;

/// What the Hub needs to set and send notifications.
pub struct Notifications {
    pub outbound: Arc<Outbound>,
    allow_hosts: Vec<String>,
    allow_private_hosts: Vec<String>,
}

impl Notifications {
    /// `None` when `notifications.enabled` is not set. Fails when the
    /// client cannot be made.
    pub fn from_config(config: &HubConfig) -> Result<Option<Notifications>, String> {
        if !config.notifications.enabled {
            return Ok(None);
        }
        let outbound = Outbound::new(&crate::config::notifications_outbound(config)?)?;
        Ok(Some(Notifications {
            outbound: Arc::new(outbound),
            allow_hosts: lower(&config.notifications.allow_hosts),
            allow_private_hosts: lower(&config.notifications.allow_private_hosts),
        }))
    }

    /// The poster of the sender.
    pub fn poster(&self) -> Arc<dyn NotifyPoster> {
        Arc::new(HubPoster {
            outbound: self.outbound.clone(),
            allow_hosts: self.allow_hosts.clone(),
        })
    }

    /// Checks an address given to `PUT .../notify` (§4): `https`, a host
    /// name, no user or password, at most [`MAX_ADDRESS`] characters; the
    /// host is one of `notifications.allow_hosts` when it is not empty, and
    /// resolves only to addresses the rule allows, or is listed in
    /// `notifications.allow_private_hosts`.
    pub async fn check(&self, text: &str) -> Result<NotifyAddress, Error> {
        let invalid = |why: &str| Error::new(ErrorCode::NotifyAddressInvalid, why.to_owned());
        if text.chars().count() > MAX_ADDRESS {
            return Err(invalid(&format!(
                "the address is longer than {MAX_ADDRESS} characters"
            )));
        }
        let url = Url::parse(text.trim()).map_err(|_| {
            invalid("the address is not a web address, such as `https://alerts.example.com/hook`")
        })?;
        if url.scheme() != "https" {
            return Err(invalid(
                "the address must start with `https://`: a notification is signed, but a call \
                 over plain `http` can be read on its way",
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(invalid(
                "the address must not hold a user name or a password",
            ));
        }
        let Some(host) = url.host_str() else {
            return Err(invalid("the address has no host"));
        };
        let host = host.to_ascii_lowercase();
        let bare = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        let listed = self.allow_private_hosts.contains(&bare);
        if bare.parse::<IpAddr>().is_ok() && !listed {
            // An address literal is a host name only when it is listed; a
            // private one is refused by the rule, naming the key.
            return Err(match self.outbound.host_problem(&bare).await {
                Some(why) => Error::new(ErrorCode::NotifyAddressRefused, why),
                None => invalid("the address must name a host, not an IP address"),
            });
        }
        if !self.allow_hosts.is_empty() && !self.allow_hosts.contains(&bare) {
            return Err(Error::new(
                ErrorCode::NotifyHostNotAllowed,
                "this Hub allows notifications only to the hosts in `notifications.allow_hosts`, \
                 and this host is not one of them",
            ));
        }
        if let Some(why) = self.outbound.host_problem(&bare).await {
            return Err(Error::new(ErrorCode::NotifyAddressRefused, why));
        }
        Ok(NotifyAddress {
            url: url.to_string(),
            host: bare,
        })
    }
}

fn lower(hosts: &[String]) -> Vec<String> {
    hosts.iter().map(|h| h.to_ascii_lowercase()).collect()
}

struct HubPoster {
    outbound: Arc<Outbound>,
    allow_hosts: Vec<String>,
}

impl HubPoster {
    /// Whether `notifications.allow_hosts` lets this address be called now:
    /// an address stored before the list was narrowed is not called.
    fn host_allowed(&self, url: &Url) -> bool {
        if self.allow_hosts.is_empty() {
            return true;
        }
        let Some(host) = url.host_str() else {
            return false;
        };
        let host = host.to_ascii_lowercase();
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        self.allow_hosts.iter().any(|h| h == bare)
    }
}

impl NotifyPoster for HubPoster {
    fn post<'a>(&'a self, post: &'a NotifyPost) -> PortFuture<'a, NotifyAnswer> {
        Box::pin(async move {
            let Ok(url) = Url::parse(&post.url) else {
                return NotifyAnswer::AddressRefused;
            };
            if !self.host_allowed(&url) {
                return NotifyAnswer::AddressRefused;
            }
            match self
                .outbound
                .post_json(&url, &post.headers, post.body.clone())
                .await
            {
                Ok(posted) => NotifyAnswer::Status {
                    status: posted.status,
                    retry_after: posted.retry_after,
                },
                Err(PostError::AddressRefused(_)) => NotifyAnswer::AddressRefused,
                Err(PostError::Connect(_)) => NotifyAnswer::Connect,
                Err(PostError::Timeout) => NotifyAnswer::Timeout,
                Err(PostError::Tls(_)) => NotifyAnswer::Tls,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_integrations::http::OutboundConfig;

    fn poster(allow_hosts: &[&str]) -> HubPoster {
        let _ = rustls::crypto::CryptoProvider::install_default(
            rustls::crypto::ring::default_provider(),
        );
        let outbound = Outbound::new(&OutboundConfig {
            allow_private_hosts: Vec::new(),
            private_hosts_key: Some("notifications.allow_private_hosts".to_owned()),
            proxy: None,
            extra_roots: None,
        })
        .unwrap();
        HubPoster {
            outbound: Arc::new(outbound),
            allow_hosts: allow_hosts.iter().map(|h| (*h).to_owned()).collect(),
        }
    }

    fn post(url: &str) -> NotifyPost {
        NotifyPost {
            url: url.to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_stored_address_whose_host_is_no_longer_listed_is_refused() {
        let poster = poster(&["hooks.example.com"]);
        let answer = poster.post(&post("https://old.example.com/hook")).await;
        assert!(matches!(answer, NotifyAnswer::AddressRefused), "{answer:?}");
        assert!(poster.host_allowed(&Url::parse("https://Hooks.Example.com/x").unwrap()));
        assert!(!poster.host_allowed(&Url::parse("https://hooks.example.com.evil.test/").unwrap()));
        // No list: every host passes this check (the others still apply).
        assert!(self::poster(&[]).host_allowed(&Url::parse("https://any.example.org/").unwrap()));
    }
}
