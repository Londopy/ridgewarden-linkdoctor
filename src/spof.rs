//! Standing alerts for single points of failure: a site or link whose failure would cut
//! sites off from here. They are judged on the links that are up now, so a link with no
//! fresh data is not taken for a second path. One that is only there while some other
//! link is down gets no alert of its own; the loss alert for that link names it instead.
//! An alert goes out once its single point of failure has lasted an hour
//! (`record::spofs_held`).

use std::collections::{BTreeMap, BTreeSet};

use ridgewarden_client::alerts::{Alert, Severity};
use ridgewarden_client::graph::Edge;

use crate::App;
use crate::links::{self, LinkState, Topology};
use crate::web::{self, View};

/// The single points of failure as the alerts see them.
pub struct Spofs {
    /// the graph of the links that are up now
    up: Topology,
    min: usize,
    /// an alert for each one that gets one, by key
    pub alerts: BTreeMap<String, Alert>,
    /// for each lost link, the ones that are only there until it is back
    left_by: BTreeMap<Edge, Vec<String>>,
}

enum Point<'a> {
    Site(&'a str),
    Link(&'a Edge),
}

/// The single points of failure in `t` that cut off at least `min` sites, sites first:
/// key, which, and what it cuts off.
fn points(t: &Topology, min: usize) -> Vec<(String, Point<'_>, &BTreeSet<String>)> {
    let sites = t
        .aps
        .iter()
        .map(|(x, cut)| (format!("spof site {x}"), Point::Site(x.as_str()), cut));
    let links = t
        .bridges
        .iter()
        .map(|(e, cut)| (format!("spof link {}|{}", e.0, e.1), Point::Link(e), cut));
    sites
        .chain(links)
        .filter(|(_, _, cut)| min > 0 && cut.len() >= min)
        .collect()
}

fn keys(t: &Topology, min: usize) -> BTreeSet<String> {
    points(t, min).into_iter().map(|(k, ..)| k).collect()
}

/// "site X" or "the A - B link".
fn describe(app: &App, p: &Point) -> String {
    let l = |n: &str| app.cfg.label(n);
    match p {
        Point::Site(x) => format!("site {}", l(x)),
        Point::Link(e) => format!("the {} - {} link", l(&e.0), l(&e.1)),
    }
}

impl Spofs {
    pub fn new(app: &App, v: &View) -> Spofs {
        let min = app.cfg.links.spof_sites;
        let here = Some(v.here.as_str()).filter(|h| !h.is_empty());
        let links_in = |state: LinkState| {
            v.pairs
                .iter()
                .filter(move |p| p.state == state)
                .map(|p| (p.a.as_str(), p.b.as_str()))
        };
        let up = links::topology_of(links_in(LinkState::Up), &v.sites, here);
        let lasting = keys(
            &links::topology_of(
                links_in(LinkState::Up).chain(links_in(LinkState::Down)),
                &v.sites,
                here,
            ),
            min,
        );
        let mut alerts = BTreeMap::new();
        let mut passing = vec![];
        for (key, p, cut) in points(&up, min) {
            let gone = match p {
                Point::Site(x) => Some(x),
                Point::Link(_) => None,
            };
            if !links::sure(&up, cut, gone, &v.observed) {
                continue;
            }
            if lasting.contains(&key) {
                alerts.insert(key.clone(), alert(app, v, key, &p, cut));
            } else {
                passing.push((key, describe(app, &p)));
            }
        }
        let mut left_by = BTreeMap::new();
        for p in v.pairs.iter().filter(|p| p.state == LinkState::Down) {
            let back = links::topology_of(
                links_in(LinkState::Up).chain([(p.a.as_str(), p.b.as_str())]),
                &v.sites,
                here,
            );
            let still = keys(&back, min);
            let ended: Vec<String> = passing
                .iter()
                .filter(|(k, _)| !still.contains(k))
                .map(|(_, d)| d.clone())
                .collect();
            if !ended.is_empty() {
                left_by.insert(p.edge(), ended);
            }
        }
        Spofs {
            up,
            min,
            alerts,
            left_by,
        }
    }

    /// Whether an open single point of failure alert stays open although it isn't active
    /// this round: it is still one but has not lasted an hour again or can't be judged
    /// now (a site stopped reporting), or it has failed, or something between it and
    /// here has, or the sites behind it have. So "resolved" goes out when it stops being
    /// the only path, not when the worst has happened.
    pub fn stays(&self, v: &View, key: &str) -> bool {
        let Some(what) = key.strip_prefix("spof ").filter(|_| self.min > 0) else {
            return false;
        };
        let cut_now = |n: &str| self.up.cut_now.contains(n);
        if let Some(x) = what.strip_prefix("site ") {
            let behind = v.pairs.iter().any(|p| {
                p.state == LinkState::Down
                    && ((p.a == x && cut_now(&p.b)) || (p.b == x && cut_now(&p.a)))
            });
            return cut_now(x)
                || behind
                || self
                    .up
                    .aps
                    .iter()
                    .any(|(s, c)| s == x && c.len() >= self.min);
        }
        let Some((a, b)) = what.strip_prefix("link ").and_then(|e| e.split_once('|')) else {
            return false;
        };
        cut_now(a)
            || cut_now(b)
            || self
                .up
                .bridges
                .iter()
                .any(|(e, c)| e.0 == a && e.1 == b && c.len() >= self.min)
    }

    /// For the loss alert of link `e`: what is the only path to part of the mesh until it
    /// is back.
    pub fn loss_note(&self, e: &Edge) -> Option<String> {
        let items = self.left_by.get(e)?;
        Some(format!(
            "Until it is back, {} {} the only path to part of the mesh.",
            web::and_list(items.clone()),
            if items.len() == 1 { "is" } else { "are" }
        ))
    }
}

fn alert(app: &App, v: &View, key: String, p: &Point, cut: &BTreeSet<String>) -> Alert {
    let l = |n: &str| app.cfg.label(n);
    let mesh = "the rest of the mesh".to_string();
    let here = if v.here.is_empty() {
        mesh.clone()
    } else {
        l(&v.here)
    };
    let (name, from, (_, showing)) = match p {
        // losing this site itself leaves nothing to be cut off "from here"
        Point::Site(x) => (
            l(x),
            if *x == v.here { mesh } else { here },
            web::trouble(v, Some(x), None),
        ),
        Point::Link(e) => (
            format!("{} - {}", l(&e.0), l(&e.1)),
            here,
            web::trouble(v, None, Some(e)),
        ),
    };
    Alert {
        key,
        severity: Severity::Info,
        title: format!("{name}: only path to part of the mesh"),
        text: spof_text(app, &describe(app, p), cut, &from, &showing),
    }
}

/// "If site X fails, A and B are cut off from Here.", and what is already wrong with it.
fn spof_text(
    app: &App,
    what: &str,
    cut: &BTreeSet<String>,
    from: &str,
    showing: &[&str],
) -> String {
    let one = cut.len() == 1;
    let mut t = format!(
        "If {what} fails, {} {} cut off from {from}.",
        web::names(app, cut),
        if one { "is" } else { "are" }
    );
    if !showing.is_empty() {
        t += &format!(" Showing now: {}.", showing.join(", "));
    }
    t + &format!(
        " A second path to {} would remove the risk.",
        if one { "it" } else { "them" }
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::routing::post;
    use axum::{Json, Router};
    use ridgewarden_client::util::now_ms;
    use serde_json::{Value, json};

    use super::*;
    use crate::history::HOUR;
    use crate::tests::{add, app};

    const MIN: i64 = 60_000;

    /// One poll of each node `ago` back, listing its neighbors.
    fn polls(app: &App, ago: i64, nodes: &[(&str, &[&str])]) {
        for (node, nbs) in nodes {
            let links: Vec<_> = nbs
                .iter()
                .map(|n| json!({"neighbor": n, "type": "RF", "snr": 25.0, "quality": 95.0}))
                .collect();
            add(
                app,
                "node.poll",
                json!({"node": node, "ok": true, "links": links}),
                now_ms() - ago,
            );
        }
    }

    /// The analysis seen from a, and its single points of failure.
    fn seen(app: &App) -> (Arc<View>, Spofs) {
        *app.here.lock().unwrap() = Some("a".into());
        app.invalidate();
        let v = app.view("a").unwrap();
        let s = Spofs::new(app, &v);
        (v, s)
    }

    fn alert_keys(s: &Spofs) -> Vec<&str> {
        s.alerts.keys().map(String::as_str).collect()
    }

    const CHAIN: &[(&str, &[&str])] = &[("a", &["b"]), ("b", &["a", "c"]), ("c", &["b"])];

    #[test]
    fn single_points_of_failure_get_standing_alerts_until_there_is_another_path() {
        let dir = tempfile::tempdir().unwrap();
        let a = app(dir.path(), "");
        polls(&a, 5 * MIN, CHAIN);
        let (_, s) = seen(&a);
        assert_eq!(
            alert_keys(&s),
            ["spof link a|b", "spof link b|c", "spof site b"]
        );
        let b = &s.alerts["spof site b"];
        assert_eq!(b.severity, Severity::Info);
        assert_eq!(
            b.text,
            "If site b fails, c is cut off from a. A second path to it would remove the risk."
        );
        let ab = &s.alerts["spof link a|b"].text;
        assert!(
            ab.starts_with("If the a - b link fails, b and c are cut off from a."),
            "{ab}"
        );
        polls(&a, 4 * MIN, &[("a", &["b", "c"]), ("c", &["a", "b"])]);
        let (v, s) = seen(&a);
        assert!(s.alerts.is_empty());
        assert!(!s.stays(&v, "spof site b"));
    }

    #[test]
    fn a_single_point_of_failure_that_fails_stays_open() {
        let dir = tempfile::tempdir().unwrap();
        let a = app(dir.path(), "");
        polls(&a, 20 * MIN, CHAIN);
        // b goes off the air: it isn't polled any more and nobody hears it
        for ago in [10 * MIN, 5 * MIN] {
            polls(&a, ago, &[("a", &[]), ("c", &[])]);
        }
        let (v, s) = seen(&a);
        assert!(s.alerts.is_empty());
        assert!(s.stays(&v, "spof site b"), "failed is not fixed");
        assert!(s.stays(&v, "spof link b|c"));
        let off = app(&dir.path().join("off"), "[links]\nspof_sites = 0");
        polls(&off, 20 * MIN, CHAIN);
        for ago in [10 * MIN, 5 * MIN] {
            polls(&off, ago, &[("a", &[]), ("c", &[])]);
        }
        let (v, s) = seen(&off);
        assert!(!s.stays(&v, "spof site b"), "alerts turned off");
    }

    #[test]
    fn a_single_point_of_failure_stays_open_while_what_is_behind_it_is_down() {
        let dir = tempfile::tempdir().unwrap();
        let a = app(dir.path(), "");
        polls(&a, 20 * MIN, CHAIN);
        // c goes off the air, so for now b cuts nothing off
        for ago in [10 * MIN, 5 * MIN] {
            polls(&a, ago, &[("a", &["b"]), ("b", &["a"])]);
        }
        let (v, s) = seen(&a);
        assert_eq!(alert_keys(&s), ["spof link a|b"]);
        assert!(s.stays(&v, "spof site b"));
        assert!(s.stays(&v, "spof link b|c"));
        assert!(!s.stays(&v, "spof site a"), "a never was one");
    }

    #[test]
    fn only_single_points_of_failure_it_can_be_sure_of_alert() {
        let dir = tempfile::tempdir().unwrap();
        let a = app(dir.path(), "");
        // c and d don't report their own links, so one between them would be invisible
        polls(&a, 5 * MIN, &[("a", &["b"]), ("b", &["a", "c", "d"])]);
        let (v, s) = seen(&a);
        assert_eq!(alert_keys(&s), ["spof link a|b", "spof site b"]);
        let ab = &s.alerts["spof link a|b"].text;
        assert!(
            ab.starts_with("If the a - b link fails, b, c and d are cut off"),
            "{ab}"
        );
        assert!(
            s.stays(&v, "spof link b|c"),
            "one opened while it was sure stays open while it can't be"
        );
    }

    #[test]
    fn spof_sites_sets_how_many_sites_a_failure_must_cut_off() {
        let dir = tempfile::tempdir().unwrap();
        let a = app(dir.path(), "[links]\nspof_sites = 2");
        polls(&a, 5 * MIN, CHAIN);
        let (v, s) = seen(&a);
        assert_eq!(alert_keys(&s), ["spof link a|b"]);
        assert!(!s.stays(&v, "spof site b"));
    }

    #[test]
    fn one_that_lasts_only_while_a_link_is_down_goes_in_that_links_loss_alert() {
        let dir = tempfile::tempdir().unwrap();
        let a = app(dir.path(), "");
        // a ring a - b - c - d - a, and then c - d drops
        polls(
            &a,
            20 * MIN,
            &[
                ("a", &["b", "d"]),
                ("b", &["a", "c"]),
                ("c", &["b", "d"]),
                ("d", &["a", "c"]),
            ],
        );
        for ago in [10 * MIN, 5 * MIN] {
            polls(
                &a,
                ago,
                &[
                    ("a", &["b", "d"]),
                    ("b", &["a", "c"]),
                    ("c", &["b"]),
                    ("d", &["a"]),
                ],
            );
        }
        let (v, s) = seen(&a);
        assert!(s.alerts.is_empty(), "{:?}", s.alerts.keys());
        let note = "Until it is back, site a, site b, the a - b link, the a - d link and \
                    the b - c link are the only path to part of the mesh.";
        assert_eq!(
            s.loss_note(&("c".into(), "d".into())).as_deref(),
            Some(note)
        );
        let loss = crate::active_alerts(&a, &v, &s)
            .into_iter()
            .find(|x| x.key == "link c|d Loss")
            .unwrap();
        assert!(loss.text.ends_with(note), "{}", loss.text);
    }

    #[test]
    fn a_link_with_no_fresh_data_is_not_a_second_path() {
        let dir = tempfile::tempdir().unwrap();
        let a = app(dir.path(), "");
        // c last reported three hours ago, with a link to a that nobody else sees
        polls(&a, 3 * 60 * MIN, &[("c", &["a", "b"])]);
        polls(&a, 5 * MIN, &[("a", &["b"]), ("b", &["a", "c"])]);
        let (v, s) = seen(&a);
        assert!(v.topo.aps.is_empty(), "the page still counts it");
        assert_eq!(
            alert_keys(&s),
            ["spof link a|b", "spof link b|c", "spof site b"]
        );
    }

    #[test]
    fn the_titles_carry_the_words_the_readme_silences_them_by() {
        let dir = tempfile::tempdir().unwrap();
        let a = app(
            dir.path(),
            "[[alerts.silence]]
matches = \"only path\"
reason = \"a second path is planned\"
review = \"2099-01-31\"",
        );
        polls(&a, 5 * MIN, CHAIN);
        let (_, s) = seen(&a);
        let titles: Vec<&str> = s.alerts.values().map(|x| x.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "a - b: only path to part of the mesh",
                "b - c: only path to part of the mesh",
                "b: only path to part of the mesh"
            ]
        );
        for t in titles {
            assert!(a.cfg.alerts.hold(t, now_ms()).is_some(), "{t}");
        }
    }

    /// A webhook that keeps what it is sent.
    async fn webhook() -> (String, Arc<Mutex<Vec<Value>>>) {
        let got = Arc::new(Mutex::new(vec![]));
        let keep = got.clone();
        let hook = Router::new().route(
            "/hook",
            post(move |Json(v): Json<Value>| {
                let keep = keep.clone();
                async move { keep.lock().unwrap().push(v) }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, hook).await });
        (url, got)
    }

    /// As if these single points of failure had been seen two hours ago, well after the
    /// app's first look.
    fn lasted(app: &App, keys: &[&str]) {
        let now = now_ms();
        let db = app.db();
        db.execute(
            "INSERT INTO spof_start (id, ms) VALUES (1, ?1)",
            [now - 4 * HOUR],
        )
        .unwrap();
        for k in keys {
            db.execute(
                "INSERT INTO spof_seen (key, first_ms) VALUES (?1, ?2)",
                rusqlite::params![k, now - 2 * HOUR],
            )
            .unwrap();
        }
    }

    /// Run one alert round; what it sent, as (state, severity, key).
    async fn round(app: &App, got: &Mutex<Vec<Value>>) -> Vec<(String, String, String)> {
        app.invalidate();
        crate::alert_round(app).await.unwrap();
        let mut out: Vec<_> = got
            .lock()
            .unwrap()
            .drain(..)
            .map(|v| {
                let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
                (s("state"), s("severity"), s("key"))
            })
            .collect();
        out.sort();
        out
    }

    fn sent(v: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
        v.iter()
            .map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn the_alert_round_sends_them_as_info_and_keeps_them_open_through_a_failure() {
        let (url, got) = webhook().await;
        let dir = tempfile::tempdir().unwrap();
        let a = app(dir.path(), &format!("[alerts]\nwebhooks = [\"{url}\"]"));
        *a.here.lock().unwrap() = Some("a".into());
        lasted(&a, &["spof link a|b", "spof link b|c", "spof site b"]);
        polls(&a, 15 * MIN, CHAIN);
        assert_eq!(
            round(&a, &got).await,
            sent(&[
                ("open", "info", "spof link a|b"),
                ("open", "info", "spof link b|c"),
                ("open", "info", "spof site b"),
            ])
        );
        // b's radio fails: its links go, and the alerts about it stay open beside the losses
        for ago in [10 * MIN, 5 * MIN] {
            polls(&a, ago, &[("a", &[]), ("b", &[]), ("c", &[])]);
        }
        assert_eq!(
            round(&a, &got).await,
            sent(&[
                ("open", "critical", "link a|b Loss"),
                ("open", "warning", "link b|c Loss"),
            ])
        );
        // back, with a second path: everything resolves
        for ago in [2 * MIN, MIN] {
            polls(
                &a,
                ago,
                &[("a", &["b", "c"]), ("b", &["a", "c"]), ("c", &["a", "b"])],
            );
        }
        assert_eq!(
            round(&a, &got).await,
            sent(&[
                ("resolved", "critical", "link a|b Loss"),
                ("resolved", "info", "spof link a|b"),
                ("resolved", "info", "spof link b|c"),
                ("resolved", "info", "spof site b"),
                ("resolved", "warning", "link b|c Loss"),
            ])
        );
    }

    #[tokio::test]
    async fn the_first_alert_round_notes_the_ones_already_there_without_a_notice() {
        let (url, got) = webhook().await;
        let dir = tempfile::tempdir().unwrap();
        let a = app(dir.path(), &format!("[alerts]\nwebhooks = [\"{url}\"]"));
        *a.here.lock().unwrap() = Some("a".into());
        polls(&a, 5 * MIN, CHAIN);
        assert!(round(&a, &got).await.is_empty());
        let noted: i64 = a
            .db()
            .query_row("SELECT count(*) FROM spof_seen", [], |r| r.get(0))
            .unwrap();
        assert_eq!(noted, 3);
    }

    #[tokio::test]
    async fn spof_sites_0_sends_nothing() {
        let (url, got) = webhook().await;
        let dir = tempfile::tempdir().unwrap();
        let a = app(
            dir.path(),
            &format!("[links]\nspof_sites = 0\n[alerts]\nwebhooks = [\"{url}\"]"),
        );
        *a.here.lock().unwrap() = Some("a".into());
        lasted(&a, &["spof link a|b", "spof link b|c", "spof site b"]);
        polls(&a, 5 * MIN, CHAIN);
        assert!(round(&a, &got).await.is_empty());
    }
}
