//! Bounded asynchronous cache of source peaks, never part of the saved timeline.
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use ave::{
    model::Clip,
    rpc::{Client, TimelineSnapshot},
};
use rune::{Latest, Waker};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Key {
    path: PathBuf,
    start: u64,
    end: u64,
}

impl Key {
    fn new(clip: &Clip) -> Self {
        Self {
            path: clip.path.clone(),
            start: clip.source_in_ms,
            end: clip.source_out_ms,
        }
    }
}

#[derive(Default)]
pub(super) struct Waveforms {
    cache: HashMap<Key, Option<Vec<f32>>>,
    keys: HashMap<u64, Key>,
    failed: HashSet<Key>,
    request: Latest<(String, Key, Result<Option<Vec<f32>>, ave::rpc::ClientError>)>,
    pending: bool,
    revision: Option<String>,
}

impl Waveforms {
    pub(super) fn set_waker(&mut self, waker: Waker) {
        self.request.set_waker(waker);
    }
    pub(super) fn invalidate(&mut self) {
        self.cache.clear();
        self.failed.clear();
        self.request.cancel();
        self.pending = false;
    }
    pub(super) fn peaks(&self, clip_id: u64) -> Option<&[f32]> {
        self.cache.get(self.keys.get(&clip_id)?)?.as_deref()
    }
    pub(super) fn poll(
        &mut self,
        client: &Client,
        snapshot: Option<&TimelineSnapshot>,
        busy: bool,
        selected: Option<u64>,
    ) -> bool {
        let revision = snapshot.map(|s| s.revision.clone());
        let mut changed = self.revision != revision;
        if changed {
            self.revision = revision;
            self.keys.clear();
            self.failed.clear();
            if let Some(s) = snapshot {
                for clip in &s.project.clips {
                    self.keys.insert(clip.id, Key::new(clip));
                }
            }
            self.cache
                .retain(|key, _| self.keys.values().any(|active| active == key));
        }
        if let Some((revision, key, result)) = self.request.take() {
            self.pending = false;
            if self.revision.as_ref() == Some(&revision) {
                match result {
                    Ok(peaks) => {
                        self.cache.insert(key, peaks);
                    }
                    Err(_) => {
                        self.failed.insert(key);
                    }
                }
                changed = true;
            }
        }
        if !busy
            && !self.pending
            && let Some(s) = snapshot
        {
            // One request at a time, maximum 128 cache entries.
            if self.cache.len() < 128
                && let Some(clip) = s
                    .project
                    .clips
                    .iter()
                    .filter(|clip| {
                        self.keys.get(&clip.id).is_some_and(|key| {
                            !self.cache.contains_key(key) && !self.failed.contains(key)
                        })
                    })
                    .min_by_key(|clip| (selected != Some(clip.id), clip.id))
            {
                let key = self.keys[&clip.id].clone();
                self.pending = true;
                self.request.request(
                    (client.clone(), clip.id, s.revision.clone(), key),
                    |(client, id, revision, key)| {
                        let result = client.waveform(id, 128, Some(&revision));
                        (revision, key, result)
                    },
                );
            }
        }
        changed
    }
}
