//! Bounded wait for a managed router's configured `connect` links to
//! establish and route.
//!
//! A managed honezd accepts local sessions as soon as its listener binds, but
//! dials its configured `connect` endpoints (operator-pinned federation links,
//! a just-applied cloud upstream) asynchronously. Anything that queries the
//! mesh right after startup (the daemon's boot-time core-node presence check
//! above all) would race that link formation and see only the local router.
//!
//! An established link does not route yet. A router routes queries and
//! messages to another router, and sends it the declarations of its clients,
//! only along its routing trees. honez computes the trees in a background task
//! that waits 100 ms after a computation before the next one
//! (`TREES_COMPUTATION_DELAY_MS` in honez), so the trees that route across a
//! new link come up to 100 ms after the link comes up, or later on a loaded
//! host. Until then, a query across the link gets a final reply and no reply.
//!
//! [`RouterLinksProbe`] closes the first race, and the part of the second race
//! that is on the local router: it polls the local router's admin space
//! (`@/<zid>/router`) until every configured endpoint has an established
//! transport link, and until the local router has a route to each router
//! behind such a link (`@/<zid>/router/route/successor/src/<zid>/dst/<router>`).
//! honez sets that route, and sends the declarations of the local clients
//! along the new trees, in one computation under the lock of its routing
//! tables. So once the route is in the admin space, the local router routes
//! across the link and has sent its declarations to the remote router.
//!
//! The route query needs the honezd of the release of the fork Peppy-bot/honez
//! that the `honez` dependency of pmi names. An upstream zenohd 1.10.2 panics
//! on that query while its trees do not cover the new router. The panic ends
//! the task that receives on the link of the probe session, so each later
//! query of the probe gets no reply and waits for its full bound.
//!
//! The probe reads the admin space of the local router only: a remote router
//! that refuses admin-space queries, or that has its admin space off, does not
//! change the result. The remote router sends the declarations behind it (the
//! liveliness tokens of other daemons, for example) when it computes its own
//! trees, which the local router does not see. The wait is bounded by the
//! caller's timeout and fail-open (an unreachable peer degrades to a
//! standalone-looking start, it never wedges startup).

use std::net::IpAddr;
use std::str::FromStr;
use std::time::Duration;

use tokio::time::Instant;

use super::{HonezEndpoint, unbracket_host};

/// How often the probe re-reads the admin space while links are still
/// pending. Establishment is normally a few tens of milliseconds after
/// honezd spawns, so a short cadence keeps the added startup latency small.
const LINKS_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Bound on a single admin-space query. The local router answers its own
/// admin space from memory, so this only protects the poll loop from a
/// stalled transport.
const ADMIN_QUERY_TIMEOUT: Duration = Duration::from_secs(1);

/// One configured `connect` endpoint, pre-parsed for matching against the
/// link destinations the router's admin space reports.
///
/// A link destination is reported with a *resolved* address (`tls/1.2.3.4:7443`
/// for a dialed `tls/router.example:7443`), so a DNS-named endpoint carries its
/// resolved IPs alongside the literal host for the comparison.
#[derive(Debug, Clone)]
struct ConfiguredEndpoint {
    /// `<proto>/<host>:<port>` with any `?config` / `#metadata` suffix removed.
    raw: String,
    protocol: String,
    /// Lowercased, without IPv6 brackets.
    host: String,
    port: u16,
    /// Addresses `host` resolves to (or parses to, for a literal IP). Empty
    /// until [`RouterLinksProbe::wait_established`] resolves it, and left empty
    /// when resolution fails; the literal comparison still applies then.
    ips: Vec<IpAddr>,
}

impl ConfiguredEndpoint {
    /// Parses a honez endpoint string (`<proto>/<host>:<port>[?config][#meta]`).
    /// Returns `None` for a form [`HonezEndpoint`] cannot represent:
    /// [`RouterLinksProbe::new`] warns about such an endpoint and skips it
    /// rather than failing the whole probe, and [`Self::matches_dst`] treats
    /// such a destination as no match.
    fn parse(endpoint: &str) -> Option<Self> {
        // An `EndPoint` may carry a `?<config>` and/or `#<metadata>` suffix;
        // the locator part before them is what a link destination reports.
        let locator = endpoint.split(['?', '#']).next().unwrap_or(endpoint).trim();
        let parsed = HonezEndpoint::from_str(locator).ok()?;
        Some(Self {
            raw: locator.to_string(),
            protocol: parsed.protocol().to_string(),
            host: unbracket_host(parsed.host()).to_ascii_lowercase(),
            port: parsed.port(),
            ips: Vec::new(),
        })
    }

    /// Whether `dst` (a link destination locator from the admin space) is this
    /// endpoint: same protocol and port, and a host that matches literally or
    /// through one of the resolved addresses.
    fn matches_dst(&self, dst: &str) -> bool {
        let Some(dst) = Self::parse(dst) else {
            return false;
        };
        if dst.protocol != self.protocol || dst.port != self.port {
            return false;
        }
        if dst.host == self.host {
            return true;
        }
        dst.host
            .parse::<IpAddr>()
            .is_ok_and(|ip| self.ips.contains(&ip))
    }
}

/// One transport session that a router admin-space reply (`@/<zid>/router`)
/// reports in `sessions[]`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AdminSession {
    /// The zid of the remote node (`peer`).
    peer: String,
    /// Whether the remote node is a router (`whatami`). Routes along trees
    /// lead only to routers, so only a router link needs a route before the
    /// wait ends.
    is_router: bool,
    /// The destinations of the session's links (`links[].dst`). Outgoing
    /// links report the dialed endpoint there, which is what configured
    /// `connect` endpoints match. An inbound link reports the ephemeral port
    /// of the remote node. When two routers dial each other, each one keeps
    /// both links in its one session with the other (honez limits the inbound
    /// links of a session only), so the outgoing link of a configured endpoint
    /// is there too.
    dsts: Vec<String>,
}

/// Parses the transport sessions of a router admin-space reply. A session
/// with no `peer` names no node to query, so it is left out.
fn admin_sessions(admin_reply: &serde_json::Value) -> Vec<AdminSession> {
    admin_reply["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|session| {
            Some(AdminSession {
                peer: session["peer"].as_str()?.to_string(),
                is_router: session["whatami"].as_str() == Some("router"),
                dsts: session["links"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|link| link["dst"].as_str())
                    .map(str::to_string)
                    .collect(),
            })
        })
        .collect()
}

/// The zids of the routers behind the configured endpoints, each once, or
/// `None` while an endpoint has no established link. An endpoint whose link
/// leads to a node that is not a router adds no zid: its link is all there is
/// to wait for.
fn linked_routers<'a>(
    endpoints: &[ConfiguredEndpoint],
    sessions: &'a [AdminSession],
) -> Option<Vec<&'a str>> {
    let mut routers: Vec<&str> = Vec::new();
    for endpoint in endpoints {
        let session = sessions
            .iter()
            .find(|session| session.dsts.iter().any(|dst| endpoint.matches_dst(dst)))?;
        if session.is_router && !routers.contains(&session.peer.as_str()) {
            routers.push(&session.peer);
        }
    }
    Some(routers)
}

/// Lock-free probe that waits for the managed router's configured `connect`
/// links to establish and route. Built by
/// [`crate::Messenger::router_links_probe`] (via the Honez adapter) from the
/// same fail-fast probe config as [`super::RouterHealthChecker`], plus the
/// active router config's `connect.endpoints`; `None` there means there is
/// nothing to wait for.
#[derive(Debug)]
pub struct RouterLinksProbe {
    probe_config: honez::config::Config,
    endpoints: Vec<ConfiguredEndpoint>,
}

impl RouterLinksProbe {
    /// Builds a probe for `endpoints`, or `None` when none of them parses (an
    /// unparseable endpoint is the operator's to dial, not ours to wait for:
    /// it is warned about and skipped).
    pub(crate) fn new(probe_config: honez::config::Config, endpoints: &[String]) -> Option<Self> {
        let endpoints: Vec<ConfiguredEndpoint> = endpoints
            .iter()
            .filter_map(|endpoint| {
                let parsed = ConfiguredEndpoint::parse(endpoint);
                if parsed.is_none() {
                    tracing::warn!(
                        endpoint,
                        "unparseable router connect endpoint; not waiting for its link"
                    );
                }
                parsed
            })
            .collect();
        if endpoints.is_empty() {
            return None;
        }
        Some(Self {
            probe_config,
            endpoints,
        })
    }

    /// The configured endpoints this probe waits for, for logging.
    pub fn endpoints(&self) -> Vec<String> {
        self.endpoints
            .iter()
            .map(|endpoint| endpoint.raw.clone())
            .collect()
    }

    /// Waits until every configured endpoint has an established link on the
    /// local router, and the local router has a route to each router behind
    /// such a link, bounded by `timeout`. Returns `true` when
    /// they all did, `false` when the bound elapsed first (callers proceed,
    /// failing open, and log). DNS-named endpoints are resolved once up front
    /// so they compare against the resolved addresses the admin space reports.
    pub async fn wait_established(mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;

        // Resolve DNS-named endpoints. A failed or slow resolution leaves that
        // endpoint literal-only (it can then only match a same-named dst),
        // never wedges the wait past the deadline.
        for endpoint in &mut self.endpoints {
            if let Ok(ip) = endpoint.host.parse::<IpAddr>() {
                endpoint.ips = vec![ip];
                continue;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let lookup = tokio::net::lookup_host((endpoint.host.as_str(), endpoint.port));
            if let Ok(Ok(addrs)) = tokio::time::timeout(remaining, lookup).await {
                endpoint.ips = addrs.map(|addr| addr.ip()).collect();
            }
        }

        // One probe session for the whole wait; per-attempt admin queries.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(Ok(session)) =
            tokio::time::timeout(remaining, honez::open(self.probe_config.clone())).await
        else {
            return false;
        };

        let established = attempt_until(deadline, || self.links_route(&session)).await;

        // The probe served its purpose either way.
        super::health::close_probe_session(session).await;
        established
    }

    /// One attempt: whether every configured endpoint has an established
    /// link and the local router has a route to each router behind them.
    async fn links_route(&self, session: &honez::Session) -> bool {
        let Some(local_zid) = session.info().routers_zid().await.next() else {
            return false;
        };
        let Some(sessions) = query_admin(session, &format!("@/{local_zid}/router"))
            .await
            .map(|reply| admin_sessions(&reply))
        else {
            return false;
        };
        let Some(routers) = linked_routers(&self.endpoints, &sessions) else {
            return false;
        };
        for router in routers {
            let route =
                format!("@/{local_zid}/router/route/successor/src/{local_zid}/dst/{router}");
            if query_admin(session, &route).await.is_none() {
                return false;
            }
        }
        true
    }
}

/// Runs `attempt` every [`LINKS_POLL_INTERVAL`] until one returns `true`, and
/// returns `true` then, or returns `false` at `deadline`. The deadline also
/// ends an attempt that runs: an attempt makes one admin query, and one more
/// for each linked router, each with a bound of its own, so the last attempt
/// alone could run past the deadline.
///
/// `attempt` is a closure that returns a future, not an async closure: the
/// compiler cannot prove that the future of an async closure is `Send` for
/// each borrow of the closure, and the daemon runs the probe in a future that
/// must be `Send`.
async fn attempt_until<Attempt, AttemptFuture>(deadline: Instant, mut attempt: Attempt) -> bool
where
    Attempt: FnMut() -> AttemptFuture,
    AttemptFuture: Future<Output = bool>,
{
    loop {
        if tokio::time::timeout_at(deadline, attempt()).await == Ok(true) {
            return true;
        }
        if Instant::now() + LINKS_POLL_INTERVAL > deadline {
            return false;
        }
        tokio::time::sleep(LINKS_POLL_INTERVAL).await;
    }
}

/// One admin-space read: queries `keyexpr` of the router this probe session
/// is connected to and returns the first reply. `None` when no reply came:
/// the admin space has no such entry (a route that honez has not computed
/// yet), or the router did not answer within the attempt bound.
async fn query_admin(session: &honez::Session, keyexpr: &str) -> Option<serde_json::Value> {
    // Callback handler per this crate's convention (see `adapters::honez` module
    // docs): the sender is dropped when the query finalizes, ending the drain.
    let (tx, rx) = flume::bounded::<serde_json::Value>(1);
    session
        .get(keyexpr)
        .timeout(ADMIN_QUERY_TIMEOUT)
        .callback(move |reply| {
            if let Ok(sample) = reply.into_result()
                && let Ok(text) = sample.payload().try_to_string()
                && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
            {
                let _ = tx.try_send(value);
            }
        })
        .await
        .ok()?;
    rx.recv_async().await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(raw: &str) -> ConfiguredEndpoint {
        ConfiguredEndpoint::parse(raw).expect("test endpoint parses")
    }

    #[test]
    fn parse_strips_config_and_metadata_suffixes() {
        let parsed = endpoint("tls/router.example:7443#iface=eth0");
        assert_eq!(parsed.raw, "tls/router.example:7443");
        assert_eq!(parsed.protocol, "tls");
        assert_eq!(parsed.host, "router.example");
        assert_eq!(parsed.port, 7443);

        let with_config = endpoint("tcp/10.0.0.7:7447?rx_buffer_size=65536");
        assert_eq!(with_config.raw, "tcp/10.0.0.7:7447");
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(ConfiguredEndpoint::parse("not-an-endpoint").is_none());
        assert!(ConfiguredEndpoint::parse("").is_none());
    }

    #[test]
    fn literal_ip_endpoint_matches_its_dst_exactly() {
        let parsed = endpoint("tcp/172.17.0.2:7447");
        assert!(parsed.matches_dst("tcp/172.17.0.2:7447"));
        // Port, protocol, and host must all agree.
        assert!(!parsed.matches_dst("tcp/172.17.0.2:7448"));
        assert!(!parsed.matches_dst("tls/172.17.0.2:7447"));
        assert!(!parsed.matches_dst("tcp/172.17.0.3:7447"));
        // An inbound link's dst is the peer's ephemeral port; never a match.
        assert!(!parsed.matches_dst("tcp/172.17.0.9:40214"));
    }

    #[test]
    fn dns_endpoint_matches_through_resolved_ips() {
        let mut parsed = endpoint("tls/router.example:7443");
        // Unresolved: only the literal name would match.
        assert!(parsed.matches_dst("tls/router.example:7443"));
        assert!(!parsed.matches_dst("tls/198.51.100.7:7443"));

        parsed.ips = vec!["198.51.100.7".parse().expect("test ip")];
        assert!(parsed.matches_dst("tls/198.51.100.7:7443"));
        assert!(!parsed.matches_dst("tls/198.51.100.8:7443"));
    }

    #[test]
    fn ipv6_hosts_compare_without_brackets() {
        let parsed = endpoint("tcp/[::1]:7447");
        assert!(parsed.matches_dst("tcp/[::1]:7447"));
        assert_eq!(parsed.host, "::1");
    }

    /// The admin session of the remote node `peer`, of `whatami`, with one
    /// link to each of `dsts`.
    fn session(peer: &str, whatami: &str, dsts: &[&str]) -> serde_json::Value {
        let links: Vec<serde_json::Value> = dsts
            .iter()
            .map(|dst| serde_json::json!({"src": "tcp/127.0.0.1:52034", "dst": dst}))
            .collect();
        serde_json::json!({"peer": peer, "whatami": whatami, "links": links})
    }

    #[test]
    fn admin_sessions_come_from_every_session() {
        let admin_reply = serde_json::json!({
            "zid": "abc",
            "sessions": [
                session("r1", "router", &["tcp/172.17.0.2:7447"]),
                session("p1", "peer", &["tcp/127.0.0.1:41822"]),
                // A session that names no node is left out.
                {"whatami": "router", "links": []},
            ]
        });
        assert_eq!(
            admin_sessions(&admin_reply),
            vec![
                AdminSession {
                    peer: "r1".to_string(),
                    is_router: true,
                    dsts: vec!["tcp/172.17.0.2:7447".to_string()],
                },
                AdminSession {
                    peer: "p1".to_string(),
                    is_router: false,
                    dsts: vec!["tcp/127.0.0.1:41822".to_string()],
                },
            ]
        );
        // A reply without sessions (or of an unexpected shape) yields none.
        assert!(admin_sessions(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn linked_routers_requires_every_endpoint() {
        let endpoints = vec![
            endpoint("tcp/172.17.0.2:7447"),
            endpoint("tcp/172.17.0.3:7447"),
        ];
        let sessions =
            |raw: serde_json::Value| admin_sessions(&serde_json::json!({ "sessions": raw }));
        let one_up = sessions(serde_json::json!([session(
            "r1",
            "router",
            &["tcp/172.17.0.2:7447"]
        )]));
        let both_up = sessions(serde_json::json!([
            session("r1", "router", &["tcp/172.17.0.2:7447"]),
            session("r2", "router", &["tcp/172.17.0.3:7447"]),
            // Unrelated inbound link noise must not confuse the check.
            session("c1", "client", &["tcp/172.17.0.9:40214"]),
        ]));
        assert_eq!(linked_routers(&endpoints, &one_up), None);
        assert_eq!(linked_routers(&endpoints, &both_up), Some(vec!["r1", "r2"]));
        assert_eq!(linked_routers(&[], &[]), Some(Vec::new()));
    }

    #[test]
    fn linked_routers_names_each_router_once_and_no_other_node() {
        let endpoints = vec![
            endpoint("tcp/172.17.0.2:7447"),
            endpoint("tcp/172.17.0.2:7448"),
            endpoint("tcp/172.17.0.4:7447"),
        ];
        let sessions = admin_sessions(&serde_json::json!({ "sessions": [
            // One router reached through two configured endpoints.
            session("r1", "router", &["tcp/172.17.0.2:7447", "tcp/172.17.0.2:7448"]),
            // A peer behind a configured endpoint routes along no trees.
            session("p1", "peer", &["tcp/172.17.0.4:7447"]),
        ]}));
        assert_eq!(linked_routers(&endpoints, &sessions), Some(vec!["r1"]));
    }

    #[test]
    fn linked_routers_finds_a_router_that_dialed_this_one_too() {
        let endpoints = vec![endpoint("tcp/172.17.0.2:7447")];
        // Two routers that pin each other: the session holds the inbound link
        // that the remote router dialed (its dst is an ephemeral port of the
        // remote router) and the link that this router dialed.
        let sessions = admin_sessions(&serde_json::json!({ "sessions": [
            session("r1", "router", &["tcp/172.17.0.2:40214", "tcp/172.17.0.2:7447"]),
        ]}));
        assert_eq!(linked_routers(&endpoints, &sessions), Some(vec!["r1"]));
    }

    #[tokio::test(start_paused = true)]
    async fn an_attempt_that_returns_true_ends_the_wait_at_once() {
        let start = Instant::now();
        let mut attempts = 0;
        let established = attempt_until(start + LINKS_POLL_INTERVAL * 10, || {
            attempts += 1;
            std::future::ready(true)
        })
        .await;
        assert!(established);
        assert_eq!(attempts, 1);
        assert_eq!(Instant::now(), start);
    }

    #[tokio::test(start_paused = true)]
    async fn attempts_repeat_each_poll_interval_while_the_next_one_starts_by_the_deadline() {
        let start = Instant::now();
        let mut attempts = 0;
        let established = attempt_until(
            start + LINKS_POLL_INTERVAL * 6 + LINKS_POLL_INTERVAL / 2,
            || {
                attempts += 1;
                std::future::ready(false)
            },
        )
        .await;
        assert!(!established);
        // Attempts start at 0, 1, ..., 6 intervals: a 7th interval ends after
        // the deadline, so the wait ends after the attempt at 6 intervals.
        assert_eq!(attempts, 7);
        assert_eq!(Instant::now(), start + LINKS_POLL_INTERVAL * 6);
    }

    #[tokio::test(start_paused = true)]
    async fn the_deadline_ends_an_attempt_that_runs() {
        let start = Instant::now();
        let deadline = start + LINKS_POLL_INTERVAL * 3;
        // The outer bound makes a wait that the deadline does not end fail
        // here, not hang: the paused clock jumps to it.
        let established = tokio::time::timeout(
            LINKS_POLL_INTERVAL * 100,
            attempt_until(deadline, std::future::pending::<bool>),
        )
        .await
        .expect("the deadline ends the wait");
        assert!(!established);
        assert_eq!(Instant::now(), deadline);
    }

    #[test]
    fn probe_construction_skips_unparseable_and_collapses_to_none() {
        let config = honez::config::Config::default();
        let probe = RouterLinksProbe::new(
            config.clone(),
            &["tcp/172.17.0.2:7447".to_string(), "garbage".to_string()],
        )
        .expect("one parseable endpoint keeps the probe");
        assert_eq!(probe.endpoints(), vec!["tcp/172.17.0.2:7447".to_string()]);

        assert!(
            RouterLinksProbe::new(config.clone(), &["garbage".to_string()]).is_none(),
            "nothing parseable ⇒ nothing to wait for"
        );
        assert!(RouterLinksProbe::new(config, &[]).is_none());
    }
}
