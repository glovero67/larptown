use std::cell::{Cell, RefCell};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

#[derive(Debug, PartialEq)]
enum Step {
    Slept { spins: u32, duration: Duration },
    Copied,
}

thread_local! {
    pub(super) static PARK: Cell<Option<bool>> = const { Cell::new(None) };
    static SPINS: Cell<u32> = const { Cell::new(0) };
    static STEPS: RefCell<Option<Sender<(Step, Sender<()>)>>> = const { RefCell::new(None) };
}

// Only the instrumented reader pauses. Dropping the reply lets it continue.
fn pause_at(step: Step) {
    STEPS.with_borrow(|steps| {
        if let Some(steps) = steps {
            let (resume, wait) = channel();
            if steps.send((step, resume)).is_ok() {
                let _ = wait.recv();
            }
        }
    });
}

pub(super) fn spin_loop() {
    std::hint::spin_loop();
    SPINS.set(SPINS.get().saturating_add(1));
}

pub(super) fn sleep(duration: Duration) {
    std::thread::sleep(duration);
    pause_at(Step::Slept {
        spins: SPINS.replace(0),
        duration,
    });
}

pub(super) fn read_words<const N: usize>(handle: u64) -> [u32; N] {
    let words = super::read_words(handle);
    pause_at(Step::Copied);
    words
}

#[test]
fn contended_reader_retries_until_the_record_is_published() {
    #[repr(align(32))]
    struct Slot([u32; 8]);
    let mut slot = Slot([0; 8]);
    let record = &raw mut slot.0;
    let handle = record as u64;
    let first = [1; 8];
    let last = [2; 8];

    std::thread::scope(|scope| {
        let (steps, events) = channel();
        let next = || {
            events
                .recv_timeout(Duration::from_secs(10))
                .expect("reader did not reach checkpoint")
        };
        let writer = super::writing(handle);
        // SAFETY: this aligned slot outlives the reader; it has not started yet.
        unsafe { (*record)[0] = first[0] };
        let reader = scope.spawn(move || {
            STEPS.set(Some(steps));
            super::read_record::<8>(handle)
        });

        let (step, resume) = next();
        assert_eq!(
            step,
            Step::Slept {
                spins: super::READ_SPINS,
                duration: Duration::from_millis(1)
            }
        );
        // SAFETY: the reader is paused after sleeping. Finish the partial record.
        unsafe { record.write(first) };
        drop(writer);
        drop(resume);

        // Other tests may briefly write a different slot in the same stripe.
        let resume = loop {
            let (step, resume) = next();
            if step == Step::Copied {
                break resume;
            }
        };
        let writer = super::writing(handle);
        // SAFETY: the reader copied the first record and is paused before validation.
        unsafe { record.write(last) };
        drop(writer);
        drop(events);
        drop(resume);
        assert_eq!(reader.join().unwrap(), last);
    });
}

#[test]
fn the_wide_stripes_separate_old_aliases_and_the_narrow_ones_are_as_before() {
    use super::{STRIPES, STRIPES_NARROW, stripe_index};
    let base = 0x1234_0000usize >> 5;
    // Slots 2 KiB apart, a heap's offsets and larger strides: apart when wide.
    for step in [64, 128, 4096 >> 5, 131072 >> 5, 1048576 >> 5] {
        assert_ne!(stripe_index(base, true), stripe_index(base + step, true));
    }
    assert!(stripe_index(base, true) < STRIPES);
    for slot in [0, 1, 63, 64, 12345, usize::MAX >> 6] {
        assert_eq!(stripe_index(slot, false), slot % 64);
        assert!(stripe_index(slot, false) < STRIPES_NARROW);
    }
}

#[test]
fn parked_readers_wait_for_the_last_writer_and_resume_together() {
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    #[repr(align(32))]
    struct Slot([u32; 8]);
    let slot = Slot([super::VIEW_TAG, 17, 23, 1, 2, 3, 4, 5]);
    let handle = slot.0.as_ptr() as u64;
    let a = super::writing(handle);
    let b = super::writing(handle);
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(move || {
                    PARK.set(Some(true));
                    super::read_record::<8>(handle)
                })
            })
            .collect();
        let word = super::stripe(handle);
        let until = Instant::now() + Duration::from_secs(5);
        while word.load(Ordering::Acquire) & super::STRIPE_PARKED == 0 && Instant::now() < until {
            std::thread::yield_now();
        }
        let parked = word.load(Ordering::Acquire) & super::STRIPE_PARKED != 0;
        drop(a);
        let still_blocked = readers.iter().all(|r| !r.is_finished());
        drop(b);
        assert!(parked && still_blocked);
        for reader in readers {
            assert_eq!(reader.join().unwrap(), slot.0);
        }
    });
}

#[test]
fn completion_before_registration_does_not_leave_a_waiter() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let word = AtomicU64::new(super::STRIPE_DONE);
    super::wait_for_writer(&word, 1);
    assert_eq!(word.load(Ordering::Acquire), super::STRIPE_DONE);
}

#[test]
fn the_park_switch_is_on_only_for_one() {
    use super::descriptor_park_setting;
    assert!(!descriptor_park_setting(None));
    assert!(!descriptor_park_setting(Some("")));
    assert!(!descriptor_park_setting(Some("0")));
    assert!(descriptor_park_setting(Some("1")));
    assert!(descriptor_park_setting(Some(" 1 ")));
}
