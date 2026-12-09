//! The DNS resolver that makes the address rules hold against DNS rebinding.
//!
//! reqwest asks this resolver for the addresses of a host name and connects to exactly the
//! ones it returns, so the addresses that were checked are the addresses that are used: a
//! second lookup that answers differently cannot happen. (An IP address in a URL never
//! reaches a resolver; the client checks those itself before it connects.)

use crate::addr::{AddressPolicy, Blocked};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::net::SocketAddr;
use std::sync::Arc;

pub struct GuardedResolver {
    policy: Arc<AddressPolicy>,
}

impl GuardedResolver {
    pub fn new(policy: Arc<AddressPolicy>) -> GuardedResolver {
        GuardedResolver { policy }
    }
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = self.policy.clone();
        Box::pin(async move {
            let host = name.as_str().to_string();
            let found: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let mut refused: Option<Blocked> = None;
            // Addresses the rules refuse are dropped; the host is usable if any remain.
            let usable: Vec<SocketAddr> = found
                .into_iter()
                .filter(|a| match policy.check(&host, a.ip()) {
                    Ok(()) => true,
                    Err(blocked) => {
                        refused.get_or_insert(blocked);
                        false
                    }
                })
                .collect();
            if usable.is_empty() {
                let err: Box<dyn std::error::Error + Send + Sync> = match refused {
                    Some(blocked) => Box::new(blocked),
                    None => format!("{host} has no address").into(),
                };
                return Err(err);
            }
            Ok(Box::new(usable.into_iter()) as Addrs)
        })
    }
}
