use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{net::TcpStream, time::timeout};

#[derive(Clone, Debug)]
pub struct Addresses {
    values: Arc<[String]>,
    selected: Arc<AtomicUsize>,
}

impl Addresses {
    fn new(values: Vec<String>) -> Self {
        Self {
            values: values.into(),
            selected: Arc::new(AtomicUsize::new(0)),
        }
    }
    pub fn values(&self) -> &[String] {
        &self.values
    }
    pub fn first(&self) -> &str {
        &self.values[0]
    }
    pub fn current(&self) -> &str {
        &self.values[self.selected.load(Ordering::Acquire)]
    }
    pub fn select(&self, index: usize) {
        self.selected.store(index, Ordering::Release);
    }
    pub fn contains(&self, host: &str) -> bool {
        self.values.iter().any(|v| v.eq_ignore_ascii_case(host))
    }
    pub fn overlaps(&self, other: &Self) -> bool {
        other.values.iter().any(|v| self.contains(v))
    }
    pub fn retarget(&self, mut url: url::Url) -> url::Url {
        url.set_host(Some(self.current()))
            .expect("validated camera address");
        url
    }
    pub async fn reachable(&self, index: usize, port: u16) -> bool {
        let host = self.values[index].trim_matches(['[', ']']);
        matches!(
            timeout(Duration::from_secs(2), TcpStream::connect((host, port))).await,
            Ok(Ok(_))
        )
    }
}

impl From<String> for Addresses {
    fn from(v: String) -> Self {
        Self::new(vec![v])
    }
}
impl From<&str> for Addresses {
    fn from(v: &str) -> Self {
        v.to_owned().into()
    }
}
impl From<&Addresses> for Addresses {
    fn from(v: &Addresses) -> Self {
        v.clone()
    }
}
impl PartialEq for Addresses {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}
impl Eq for Addresses {}
// The first configured host is the stable namespace for disk caches.
impl fmt::Display for Addresses {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.first())
    }
}
impl Serialize for Addresses {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.values.len() == 1 {
            self.first().serialize(s)
        } else {
            self.values().serialize(s)
        }
    }
}
impl<'de> Deserialize<'de> for Addresses {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            Single(String),
            List(Vec<String>),
        }
        let values = match Input::deserialize(d)? {
            Input::Single(s) => vec![s],
            Input::List(list) => list,
        };
        let mut unique = BTreeSet::new();
        if values.is_empty()
            || !values.iter().all(|v| {
                url::Host::parse(v).is_ok_and(|host| host.to_string().eq_ignore_ascii_case(v))
                    && unique.insert(v.to_ascii_lowercase())
            })
        {
            return Err(D::Error::custom(
                "camera hosts must be a nonempty ordered list of distinct hostnames or IP addresses",
            ));
        }
        Ok(Self::new(values))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecoverySettings {
    pub default_seconds: u32,
    pub cameras: BTreeMap<String, u32>,
}
impl Default for RecoverySettings {
    fn default() -> Self {
        Self {
            default_seconds: 60,
            cameras: BTreeMap::new(),
        }
    }
}
impl RecoverySettings {
    pub fn valid(&self) -> bool {
        (1..=86400).contains(&self.default_seconds)
            && self.cameras.len() <= 1024
            && self
                .cameras
                .iter()
                .all(|(id, seconds)| crate::config::valid_id(id) && (1..=86400).contains(seconds))
    }
    pub fn seconds(&self, identity: Option<&str>) -> u32 {
        identity
            .and_then(|id| self.cameras.get(id))
            .copied()
            .unwrap_or(self.default_seconds)
    }
}

// A healthy connection only looks back on a recovery tick. An outage restarts ordered selection.
pub async fn choose<F, R>(
    count: usize,
    active: Option<usize>,
    recover: bool,
    mut reachable: F,
) -> Option<usize>
where
    F: FnMut(usize) -> R,
    R: Future<Output = bool>,
{
    if let Some(i) = active
        && reachable(i).await
    {
        if recover {
            for previous in (0..i).rev() {
                if reachable(previous).await {
                    return Some(previous);
                }
            }
        }
        return Some(i);
    }
    for i in 0..count {
        if Some(i) != active && reachable(i).await {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn ordered_fallback_and_recovery_probe_only_eligible_addresses() {
        for (active, recover, up, expected, probes) in [
            (None, false, [false, true, true], Some(1), vec![0, 1]),
            (Some(0), true, [true, false, false], Some(0), vec![0]),
            (Some(1), false, [true, true, false], Some(1), vec![1]),
            (Some(2), true, [true, true, true], Some(1), vec![2, 1]),
            (Some(2), true, [true, false, true], Some(0), vec![2, 1, 0]),
            (Some(1), true, [false, false, false], None, vec![1, 0, 2]),
        ] {
            let mut seen = Vec::new();
            let result = choose(3, active, recover, |i| {
                seen.push(i);
                std::future::ready(up[i])
            })
            .await;
            assert_eq!((result, seen), (expected, probes));
        }
    }
    #[test]
    fn legacy_and_ordered_addresses_share_selection_only_between_clones() {
        let old: Addresses = serde_json::from_str(r#""localhost""#).unwrap();
        let hosts: Addresses = serde_json::from_str(r#"["localhost","127.0.0.1"]"#).unwrap();
        let peer = hosts.clone();
        hosts.select(1);
        assert!(old.overlaps(&hosts));
        assert_eq!(peer.current(), "127.0.0.1");
        for invalid in ["[]", r#"["localhost","LOCALHOST"]"#, r#"["bad/host"]"#] {
            assert!(serde_json::from_str::<Addresses>(invalid).is_err());
        }
    }
}
