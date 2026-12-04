//! C-3a T9 (c), (d): completion's clock evidence is a fact of its own
//! capture and its own published sample (Root's ruling §8.2). Each
//! extraction carries one sample's id, `u2` and receive bracket, never a
//! mix; a later publication or invalidation changes the next extraction,
//! never one already taken. The interleaving is controlled: a hook between
//! the read of the sample's metadata and the read of its receive bracket
//! tries to publish another sample from another thread, which must wait for
//! the one lock. Real native captures; no fake clock.
use std::{cell::RefCell, sync::mpsc, thread::JoinHandle, time::Duration as StdDuration};

use super::*;

thread_local! {
    static HOOK: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

/// The extraction's hook point, between the metadata and the receive read.
pub(super) fn between_metadata_and_receive() {
    if let Some(hook) = HOOK.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

const EPOCH: Uuid = Uuid::from_u128(7);

fn state(clock: &NativeClock) -> Arc<Mutex<ClockState>> {
    Arc::new(Mutex::new(ClockState {
        generation: 0,
        closing: false,
        published: None,
        start: clock.initial_capture(),
        last_valid: None,
        faults: 0,
        active_faults: 0,
    }))
}

/// One sample of this epoch on two fresh captures, as the owner publishes
/// it: its id, `u2` and receive bracket.
struct Sample {
    id: Uuid,
    send: RawClockCapture,
    receive: RawClockCapture,
}

impl Sample {
    fn take(shared: &Mutex<ClockState>, clock: &NativeClock, id: u128) -> Self {
        let mut state = shared.lock().unwrap();
        let send = state.capture_native(clock, EPOCH).unwrap();
        let receive = state.capture_native(clock, EPOCH).unwrap();
        Self { id: Uuid::from_u128(id), send, receive }
    }

    fn raw(&self) -> robson_exec::clock_records::RawClockSample {
        robson_exec::clock_records::RawClockSample {
            id: self.id,
            tenant: Uuid::from_u128(4),
            venue: VenueId::new("binance:spot"),
            send: self.send,
            receive: self.receive,
            server_ms: self.receive.wall_seconds * 1_000
                + i64::from(self.receive.wall_nanoseconds / 1_000_000),
        }
    }

    fn u2(&self) -> i128 {
        self.raw().numbers().unwrap().u2
    }

    /// What an extraction of this sample alone carries.
    fn tuple(&self) -> (Uuid, i128, RawClockCapture) {
        (self.id, self.u2(), self.receive)
    }

    fn publish(&self, state: &mut ClockState) {
        let raw = self.raw();
        let sample = Published {
            id: raw.id,
            arithmetic: raw.arithmetic().unwrap(),
            u2: raw.numbers().unwrap().u2,
            receive: raw.receive,
        };
        let generation = state.generation;
        state.publish(generation, sample, self.receive.end_tick().unwrap()).unwrap();
    }
}

fn extract(
    shared: &Mutex<ClockState>,
    clock: &NativeClock,
) -> Result<super::BoundaryEvidence, TimeError> {
    super::boundary_evidence(shared, clock, EPOCH, &CancellationToken::new())
}

fn tuple(evidence: &super::BoundaryEvidence) -> (Uuid, i128, RawClockCapture) {
    (evidence.sample, evidence.u2, evidence.receive)
}

/// T9 (c): publish A, extract, publish B, extract: each extraction carries
/// its own sample's id, `u2` and receive, and its own fresh capture after
/// that receive. An invalidation after an extraction leaves it as taken and
/// refuses the next; an invalidation before any extraction refuses it.
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    target_pointer_width = "64",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn each_extraction_is_one_sample_and_survives_a_later_invalidation() {
    let clock = NativeClock::initialize().unwrap();
    let shared = state(&clock);
    let a = Sample::take(&shared, &clock, 1);
    a.publish(&mut shared.lock().unwrap());
    let first = extract(&shared, &clock).unwrap();
    assert_eq!(tuple(&first), a.tuple());
    assert!(first.mark.after_ns >= a.receive.after_ns, "a fresh capture after the receive");

    let b = Sample::take(&shared, &clock, 2);
    b.publish(&mut shared.lock().unwrap());
    let second = extract(&shared, &clock).unwrap();
    assert_eq!(tuple(&second), b.tuple());
    assert_ne!(a.receive, b.receive);
    assert_eq!(tuple(&first), a.tuple(), "the first extraction is a fact of A");

    let kept = second;
    shared.lock().unwrap().invalidate(ClockFault::StaleSample);
    assert_eq!(kept, second, "the extracted evidence is unchanged by a later invalidation");
    assert_eq!(extract(&shared, &clock).err(), Some(TimeError::Native));

    let fresh = state(&clock);
    let c = Sample::take(&fresh, &clock, 3);
    c.publish(&mut fresh.lock().unwrap());
    fresh.lock().unwrap().invalidate(ClockFault::Native);
    assert_eq!(extract(&fresh, &clock).err(), Some(TimeError::Native));
    fresh.lock().unwrap().begin_closing();
    assert_eq!(extract(&fresh, &clock).err(), Some(TimeError::Closing));
}

/// T9 (d), the controlled interleaving: with A published, the hook between
/// the metadata read and the receive read spawns a thread publishing B and
/// waits for it at most 200 ms. Under the one lock the thread is still
/// blocked when the hook returns, the extraction is wholly A's, and B lands
/// after it, so the next extraction is wholly B's. A split lock lets B land
/// between the reads: A's id with B's receive.
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    target_pointer_width = "64",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn a_publication_racing_the_extraction_waits_for_its_one_lock() {
    let clock = NativeClock::initialize().unwrap();
    let shared = state(&clock);
    let a = Sample::take(&shared, &clock, 1);
    a.publish(&mut shared.lock().unwrap());
    let b = Sample::take(&shared, &clock, 2);
    let b_tuple = b.tuple();

    let blocked = Arc::new(Mutex::new(None::<bool>));
    let racer: Arc<Mutex<Option<JoinHandle<()>>>> = Arc::default();
    {
        let (shared, blocked, racer) =
            (Arc::clone(&shared), Arc::clone(&blocked), Arc::clone(&racer));
        HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let (landed, landing) = mpsc::channel();
                let thread = std::thread::spawn(move || {
                    b.publish(&mut shared.lock().unwrap());
                    let _ = landed.send(());
                });
                let waited = landing.recv_timeout(StdDuration::from_millis(200));
                *blocked.lock().unwrap() = Some(waited.is_err());
                *racer.lock().unwrap() = Some(thread);
            }));
        });
    }
    let extracted = extract(&shared, &clock).unwrap();
    assert_eq!(*blocked.lock().unwrap(), Some(true), "B waited for the extraction's lock");
    assert_eq!(tuple(&extracted), a.tuple(), "wholly A's, never A's id with B's receive");
    let thread = racer.lock().unwrap().take().expect("the hook ran");
    thread.join().unwrap();
    let next = extract(&shared, &clock).unwrap();
    assert_eq!(tuple(&next), b_tuple, "B landed after the extraction");
}
