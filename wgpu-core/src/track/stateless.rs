use alloc::{sync::Arc, vec::Vec};
use core::slice::Iter;

use crate::{resource::Trackable, track::TrackerIndex, FastIndexMap};

/// Retain groups in first-use order for submission, including unconsumed bindings.
/// A retained group keeps its device-local tracker index live until the tracker clears.
#[derive(Debug)]
pub(crate) struct BindGroupTracker<T> {
    groups: FastIndexMap<TrackerIndex, (Arc<T>, usize)>,
    render_pass: usize,
}

impl<T: Trackable> BindGroupTracker<T> {
    pub(super) fn new() -> Self {
        Self {
            groups: FastIndexMap::default(),
            render_pass: 0,
        }
    }

    /// Start a fresh render usage scope without revisiting earlier groups.
    pub(crate) fn begin_render_pass(&mut self) {
        self.render_pass += 1;
    }

    /// Retain a same-device group and report whether to merge it into this render pass.
    /// Compute and ray tracing merge per dispatch, independently of this tracker.
    pub(crate) fn track(&mut self, group: &Arc<T>, render: bool) -> bool {
        debug_assert!(!render || self.render_pass != 0);
        let (retained, last_pass) = self
            .groups
            .entry(group.tracker_index())
            .or_insert_with(|| (group.clone(), 0));
        debug_assert!(Arc::ptr_eq(retained, group));
        if !render || *last_pass == self.render_pass {
            return false;
        }
        *last_pass = self.render_pass;
        true
    }

    /// Visit each distinct group once under the submission's snatch guard.
    pub(crate) fn used_resources(&self) -> impl Iterator<Item = &Arc<T>> {
        self.groups.values().map(|(group, _)| group)
    }

    /// Release the groups before this command tracker returns to the allocator.
    pub(super) fn clear(&mut self) {
        self.groups.clear();
        self.render_pass = 0;
    }
}

/// A tracker that holds strong references to resources.
///
/// This is only used to keep resources alive.
#[derive(Debug)]
pub(crate) struct StatelessTracker<T> {
    resources: Vec<Arc<T>>,
}

impl<T> StatelessTracker<T> {
    pub fn new() -> Self {
        Self {
            resources: Vec::new(),
        }
    }

    /// Release retained resources while keeping the backing storage.
    pub(super) fn clear(&mut self) {
        self.resources.clear();
    }

    /// Retain a borrowed resource once across adjacent uses.
    pub(crate) fn retain(&mut self, resource: &Arc<T>) {
        if !self
            .resources
            .last()
            .is_some_and(|last| Arc::ptr_eq(last, resource))
        {
            self.resources.push(resource.clone());
        }
    }

    /// Inserts a single resource into the resource tracker.
    ///
    /// Returns a reference to the newly inserted resource.
    /// (This allows avoiding a clone/reference count increase in many cases.)
    pub fn insert_single(&mut self, resource: Arc<T>) -> &Arc<T> {
        self.resources.push(resource);
        unsafe { self.resources.last().unwrap_unchecked() }
    }
}

impl<'a, T> IntoIterator for &'a StatelessTracker<T> {
    type Item = &'a Arc<T>;
    type IntoIter = Iter<'a, Arc<T>>;

    fn into_iter(self) -> Self::IntoIter {
        self.resources.iter()
    }
}

#[test]
fn adjacent_references_keep_one_owner_and_clear_releases_it() {
    let mut tracker = StatelessTracker::new();
    let a = Arc::new(1);
    let b = Arc::new(1);
    tracker.retain(&a);
    tracker.retain(&a);
    tracker.retain(&b);
    assert_eq!(Arc::strong_count(&a), 2);
    assert_eq!(Arc::strong_count(&b), 2);
    tracker.clear();
    assert_eq!(Arc::strong_count(&a), 1);
    assert_eq!(Arc::strong_count(&b), 1);
}

#[test]
fn repeated_bindings_merge_per_render_pass_and_validate_per_command_buffer() {
    struct Group(TrackerIndex);
    impl Trackable for Group {
        fn tracker_index(&self) -> TrackerIndex {
            self.0
        }
    }

    let mut tracker = BindGroupTracker::new();
    let groups = [9, 3, 42, 7].map(|i| Arc::new(Group(TrackerIndex(i))));
    assert!(!tracker.track(&groups[0], false));
    for _ in 0..2 {
        tracker.begin_render_pass();
        for i in 0..150 {
            assert_eq!(tracker.track(&groups[i % 3], true), i < 3);
        }
        // A group replaced before dispatch still participates in submit validation.
        assert!(!tracker.track(&groups[3], false));
    }
    assert!(tracker
        .used_resources()
        .zip(&groups)
        .all(|(actual, expected)| Arc::ptr_eq(actual, expected)));
    assert_eq!(tracker.used_resources().count(), groups.len());
    for group in &groups {
        assert_eq!(Arc::strong_count(group), 2);
    }
    tracker.clear();
    assert_eq!(tracker.used_resources().count(), 0);
    assert_eq!(Arc::strong_count(&groups[0]), 1);
    tracker.begin_render_pass();
    assert!(tracker.track(&groups[0], true));
}
