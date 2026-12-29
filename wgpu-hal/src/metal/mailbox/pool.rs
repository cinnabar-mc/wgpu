//! Ownership of pooled images across rendering, presentation and their GPU completions.

/// Three images can be held by display drawables, one is the newest frame and one is being
/// rendered. Each costs a full-size render target: 20 MB at 3440x1440 with a 4-byte format.
pub(super) const SLOTS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub index: usize,
    pub serial: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Owner {
    #[default]
    None,
    Renderer,
    Ready,
    Presenter,
}

#[derive(Clone, Copy, Debug, Default)]
struct Slot {
    owner: Owner,
    serial: u64,    // the acquisition `owner` belongs to
    submitted: u64, // render submissions so far; each signals its own value on the image's event
    completed: u64, // how many of those the GPU has finished
    failed: bool,
}

impl Slot {
    fn is_rendering(&self) -> bool {
        self.completed != self.submitted
    }
}

/// Which published images a presenter may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Admission {
    /// Images still rendering too; the copy waits for them on the GPU.
    Submitted,
    /// Only finished images, so a slow frame cannot make the copy miss its display deadline.
    Rendered,
}

#[derive(Debug)]
pub(super) struct Pool {
    slots: [Slot; SLOTS],
    next: u64,
    admission: Admission,
    max_rendering: usize,
    pub stopped: bool,
}

impl Pool {
    /// `max_rendering` bounds how many unfinished frames the CPU may run ahead of the GPU.
    pub fn new(admission: Admission, max_rendering: usize) -> Self {
        Self {
            slots: [Slot::default(); SLOTS],
            next: 0,
            admission,
            max_rendering,
            stopped: false,
        }
    }

    fn owned(&mut self, key: Key, owner: Owner) -> Option<&mut Slot> {
        let slot = &mut self.slots[key.index];
        (slot.owner == owner && slot.serial == key.serial).then_some(slot)
    }

    /// Reserves an image that no owner, render or copy still uses.
    pub fn acquire(&mut self) -> Option<Key> {
        let rendering = self.slots.iter().filter(|slot| slot.is_rendering()).count();
        if self.stopped || rendering >= self.max_rendering {
            return None;
        }
        let index = self
            .slots
            .iter()
            .position(|slot| slot.owner == Owner::None && !slot.is_rendering())?;
        self.next += 1;
        let slot = &mut self.slots[index];
        slot.owner = Owner::Renderer;
        slot.serial = self.next;
        slot.failed = false;
        Some(Key {
            index,
            serial: self.next,
        })
    }

    /// Counts a render submission and returns the event value it must signal.
    pub fn begin_render(&mut self, key: Key) -> u64 {
        let slot = &mut self.slots[key.index];
        slot.submitted += 1;
        slot.submitted
    }

    /// Records a finished submission. After a failure, returns the value to signal from the CPU
    /// once nothing else can signal the event, so a copy already waiting for it can finish.
    pub fn end_render(&mut self, index: usize, success: bool) -> Option<u64> {
        let slot = &mut self.slots[index];
        slot.completed += 1;
        slot.failed |= !success;
        if slot.failed && slot.owner == Owner::Ready {
            slot.owner = Owner::None;
        }
        let unblock = (slot.failed && !slot.is_rendering()).then_some(slot.submitted);
        self.supersede();
        unblock
    }

    /// Offers a rendered image to the presenter, replacing older ones.
    pub fn publish(&mut self, key: Key) {
        let stopped = self.stopped;
        if let Some(slot) = self.owned(key, Owner::Renderer) {
            slot.owner = if stopped || slot.failed {
                Owner::None
            } else {
                Owner::Ready
            };
        }
        self.supersede();
    }

    fn newest(&self) -> Option<usize> {
        (0..SLOTS)
            .filter(|&index| {
                let slot = &self.slots[index];
                slot.owner == Owner::Ready
                    && (self.admission == Admission::Submitted || !slot.is_rendering())
            })
            .max_by_key(|&index| self.slots[index].serial)
    }

    /// Drops every published image older than the newest one the presenter may take.
    fn supersede(&mut self) {
        let Some(newest) = self.newest() else { return };
        let serial = self.slots[newest].serial;
        for slot in &mut self.slots {
            if slot.owner == Owner::Ready && slot.serial < serial {
                slot.owner = Owner::None;
            }
        }
    }

    /// Whether the presenter has an image to take.
    pub fn has_ready(&self) -> bool {
        self.newest().is_some()
    }

    /// Reserves the newest image until its copy completes, with the event value to wait for.
    pub fn take(&mut self) -> Option<(Key, u64)> {
        let index = self.newest()?;
        let slot = &mut self.slots[index];
        slot.owner = Owner::Presenter;
        let key = Key {
            index,
            serial: slot.serial,
        };
        Some((key, slot.submitted))
    }

    /// Whether an image being copied may still be shown: not stopped, and no failed render.
    pub fn is_presentable(&self, key: Key) -> bool {
        let slot = &self.slots[key.index];
        !self.stopped && slot.serial == key.serial && !slot.failed
    }

    /// Ends an acquisition that was not published.
    pub fn abandon(&mut self, key: Key) {
        if let Some(slot) = self.owned(key, Owner::Renderer) {
            slot.owner = Owner::None;
        }
    }

    /// Ends a presenter's use of an image.
    pub fn release(&mut self, key: Key) {
        if let Some(slot) = self.owned(key, Owner::Presenter) {
            slot.owner = Owner::None;
        }
    }

    /// Cancels admission and published images; the GPU retires the rest through its callbacks.
    pub fn stop(&mut self) {
        self.stopped = true;
        for slot in &mut self.slots {
            if slot.owner == Owner::Ready {
                slot.owner = Owner::None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(admission: Admission) -> Pool {
        Pool::new(admission, SLOTS)
    }

    /// Acquires, submits and publishes one frame whose rendering has not finished.
    fn submit(pool: &mut Pool) -> Key {
        let key = pool.acquire().unwrap();
        pool.begin_render(key);
        pool.publish(key);
        key
    }

    fn take(pool: &mut Pool) -> Option<Key> {
        pool.take().map(|(key, _)| key)
    }

    #[test]
    fn submitted_images_are_presentable_before_they_finish_rendering() {
        let mut pool = pool(Admission::Submitted);
        let key = pool.acquire().unwrap();
        assert_eq!(pool.begin_render(key), 1);
        assert_eq!(pool.begin_render(key), 2);
        assert!(!pool.has_ready(), "an unpublished frame is not presentable");
        pool.publish(key);
        assert_eq!(
            pool.take(),
            Some((key, 2)),
            "the copy waits for the last submission"
        );
        assert!(!pool.has_ready());
    }

    #[test]
    fn deadline_presenters_keep_the_finished_image_until_a_newer_one_finishes() {
        let mut pool = pool(Admission::Rendered);
        let first = submit(&mut pool);
        assert!(!pool.has_ready());
        pool.end_render(first.index, true);
        let second = submit(&mut pool);
        assert_eq!(take(&mut pool), Some(first));
        assert!(!pool.has_ready());
        pool.end_render(second.index, true);
        let third = submit(&mut pool);
        pool.end_render(third.index, true);
        assert_eq!(take(&mut pool), Some(third), "finished images never queue");
        assert!(!pool.has_ready());
    }

    #[test]
    fn superseded_images_are_reused_only_after_rendering_finishes() {
        let mut pool = pool(Admission::Submitted);
        let keys: [Key; SLOTS] = core::array::from_fn(|_| submit(&mut pool));
        assert!(pool.acquire().is_none(), "every image is still rendering");
        pool.end_render(keys[1].index, true);
        assert_eq!(pool.acquire().unwrap().index, keys[1].index);
        assert_eq!(take(&mut pool), Some(keys[SLOTS - 1]));
    }

    #[test]
    fn copied_images_are_reused_only_after_both_the_render_and_the_copy_finish() {
        for copy_first in [true, false] {
            let mut pool = pool(Admission::Submitted);
            let key = submit(&mut pool);
            assert_eq!(take(&mut pool), Some(key));
            let others: [Key; SLOTS - 1] = core::array::from_fn(|_| pool.acquire().unwrap());
            if copy_first {
                pool.release(key);
            } else {
                pool.end_render(key.index, true);
            }
            assert!(pool.acquire().is_none());
            if copy_first {
                pool.end_render(key.index, true);
            } else {
                pool.release(key);
            }
            assert_eq!(pool.acquire().unwrap().index, key.index);
            assert!(others.iter().all(|other| other.index != key.index));
        }
    }

    #[test]
    fn unfinished_frames_are_bounded_below_the_pool_size() {
        let mut pool = Pool::new(Admission::Submitted, 3);
        let keys: [Key; 3] = core::array::from_fn(|_| submit(&mut pool));
        assert!(pool.acquire().is_none());
        pool.end_render(keys[0].index, true);
        assert!(pool.acquire().is_some());
    }

    #[test]
    fn late_completion_never_replaces_a_newer_displayed_image() {
        let mut pool = pool(Admission::Rendered);
        let old = submit(&mut pool);
        let new = submit(&mut pool);
        pool.end_render(new.index, true);
        assert_eq!(take(&mut pool), Some(new));
        pool.end_render(old.index, true);
        assert!(!pool.has_ready());
        let reused = pool.acquire().unwrap();
        assert_eq!(reused.index, old.index);
        pool.abandon(old);
        pool.publish(reused);
        assert!(
            pool.has_ready(),
            "old handles cannot release a new acquisition"
        );
    }

    #[test]
    fn failed_renders_are_dropped_and_unblock_a_waiting_copy_once_the_event_is_idle() {
        let mut pool = pool(Admission::Submitted);
        let dropped = submit(&mut pool);
        assert_eq!(pool.end_render(dropped.index, false), Some(1));
        assert!(!pool.has_ready());

        let taken = pool.acquire().unwrap();
        assert_eq!(taken.index, dropped.index);
        pool.begin_render(taken);
        pool.begin_render(taken);
        pool.publish(taken);
        assert_eq!(pool.take(), Some((taken, 3)));
        assert!(pool.is_presentable(taken));
        assert_eq!(
            pool.end_render(taken.index, false),
            None,
            "the GPU may still signal a later value"
        );
        assert!(!pool.is_presentable(taken), "a taken image can still fail");
        assert_eq!(pool.end_render(taken.index, true), Some(3));
        assert!(!pool.is_presentable(taken));
    }

    #[test]
    fn stopping_retires_every_image_without_publishing_it() {
        let mut pool = pool(Admission::Submitted);
        let ready = submit(&mut pool);
        let acquired = pool.acquire().unwrap();
        pool.begin_render(acquired);
        pool.stop();
        assert!(!pool.has_ready());
        pool.publish(acquired);
        assert!(!pool.has_ready());
        assert_eq!(pool.acquire(), None);
        pool.end_render(ready.index, true);
        pool.end_render(acquired.index, true);
        assert!(pool
            .slots
            .iter()
            .all(|slot| slot.owner == Owner::None && !slot.is_rendering()));
    }
}
