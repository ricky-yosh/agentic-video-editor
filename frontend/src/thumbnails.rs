//! Read-only asynchronous source stills; not part of the saved project.
use ave::{
    model::{Clip, MediaInfo, TrackKind},
    rpc::{Client, Thumbnail, TimelineSnapshot},
};
use rune::{Latest, Pixels, Waker};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct Key {
    pub path: PathBuf,
    pub time_ms: u64,
}
impl Key {
    pub fn clip(c: &Clip) -> Self {
        Self {
            path: c.path.clone(),
            time_ms: c.source_in_ms + (c.duration_ms / 2).min(500),
        }
    }
    pub fn staged(info: &MediaInfo) -> Self {
        Self {
            path: info.path.clone(),
            time_ms: (info.duration_ms / 2).min(500),
        }
    }
}
type Response = (
    String,
    Key,
    Result<Option<Thumbnail>, ave::rpc::ClientError>,
);
#[derive(Default)]
pub(super) struct Thumbnails {
    cache: HashMap<Key, Option<Pixels>>,
    request: Latest<Response>,
    pending: bool,
    revision: Option<String>,
}
impl Thumbnails {
    pub fn set_waker(&mut self, waker: Waker) {
        self.request.set_waker(waker);
    }
    pub fn invalidate(&mut self) {
        self.cache.clear();
        self.request.cancel();
        self.pending = false;
    }
    pub fn get(&self, key: &Key) -> Option<&Pixels> {
        self.cache.get(key)?.as_ref()
    }
    pub fn cached(&self, key: &Key) -> bool {
        self.cache.contains_key(key)
    }
    pub fn poll(
        &mut self,
        client: &Client,
        snapshot: Option<&TimelineSnapshot>,
        busy: bool,
        selected: Option<u64>,
        mut keys: Vec<Key>,
    ) -> bool {
        let revision = snapshot.map(|s| s.revision.clone());
        let mut changed = revision != self.revision;
        if changed {
            self.invalidate();
            self.revision = revision;
        }
        if let Some(s) = snapshot {
            let mut clips = s
                .project
                .clips
                .iter()
                .filter(|c| {
                    s.project
                        .tracks
                        .iter()
                        .any(|t| t.id == c.track_id && t.kind == TrackKind::Video)
                })
                .collect::<Vec<_>>();
            clips.sort_by_key(|c| (selected != Some(c.id), c.id));
            keys.extend(clips.into_iter().map(Key::clip));
        }
        let mut seen = HashSet::new();
        keys.retain(|k| seen.insert(k.clone()));
        keys.truncate(48);
        self.cache.retain(|k, _| keys.contains(k));
        if let Some((rev, key, result)) = self.request.take() {
            self.pending = false;
            if self.revision.as_ref() == Some(&rev) && keys.contains(&key) {
                self.cache.insert(
                    key,
                    result
                        .ok()
                        .flatten()
                        .map(|t| Pixels::from_rgba(t.width, t.height, t.rgba)),
                );
                changed = true;
            }
        }
        if !busy
            && !self.pending
            && let Some(rev) = self.revision.clone()
            && let Some(key) = keys.into_iter().find(|k| !self.cache.contains_key(k))
        {
            self.pending = true;
            self.request
                .request((client.clone(), rev, key), |(client, revision, key)| {
                    let result = client.thumbnail(&key.path, key.time_ms, Some(&revision));
                    (revision, key, result)
                });
        }
        changed
    }
}
