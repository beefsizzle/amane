use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, Once, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use async_io::Timer;
use futures_lite::FutureExt;
use zbus::blocking::Connection;
use zbus::message::Message;
use zbus::zvariant::OwnedObjectPath;

use super::lock::Lock;
use crate::dbus::{Bus, Signal};
use crate::wayland::IdleTimeout;

/*
 * unlocking with a fingerprint through fprintd, next to the password. pam_fprintd can't run alongside a password
 * prompt, it holds the conversation until a finger comes or it times out
 */
const NAME: &str = "net.reactivated.Fprint";
const MANAGER_PATH: &str = "/net/reactivated/Fprint/Manager";
const MANAGER: &str = "net.reactivated.Fprint.Manager";
const DEVICE: &str = "net.reactivated.Fprint.Device";

// what the reader is doing for the lock screen
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fingerprint {
    // not turned on, or the session isn't locked
    #[default]
    Off,

    // no reader, no enrolled finger, or the reader is busy or failed
    Unavailable,

    Listening,

    Retry,

    NoMatch,

    // given back while there's no input, the next key or mouse movement brings it back
    Resting,

    // given back until the next lock, the password still works
    TooManyTries,
}

static ENABLED: AtomicBool = AtomicBool::new(false);

// counts locks, so an answer meant for an earlier lock changes nothing
static ROUND: AtomicU64 = AtomicU64::new(0);

static ON: AtomicBool = AtomicBool::new(false);

// the reader this lock holds, and who may speak for it
struct Claim {
    round: u64,
    owner: String, // fprintd's unique name, like :1.83
    device: String,
    since: Instant,
}

// the main thread takes this to unlock, so it's never held across a call to fprintd
static CLAIMED: Mutex<Option<Claim>> = Mutex::new(None);

// rejected fingers in this lock, changed only while holding CLAIMED
static MISSES: AtomicU32 = AtomicU32::new(0);

static WORKING: Mutex<()> = Mutex::new(());

static WATCHING: Once = Once::new();

// set after a minute without input, listening to an empty chair only heats the reader
static AWAY: AtomicBool = AtomicBool::new(false);

/*
 * set from the moment the machine goes to sleep until it wakes. fprintd suspends the reader first, and one that's
 * released while suspended stays open, so every later claim fails until fprintd starts over
 */
static ASLEEP: Mutex<bool> = Mutex::new(false);
static WOKEN: Condvar = Condvar::new();

static FAILED_AT: Mutex<Option<Instant>> = Mutex::new(None);
static COOL_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

// how long a busy or broken reader waits before another try
const RETRY_AFTER: Duration = Duration::from_secs(3);

// a second error this soon after the first isn't a passing one
const AGAIN_WITHIN: Duration = Duration::from_secs(10);

// a little longer than libfprint keeps an overheated reader from starting
const COOL_FOR: Duration = Duration::from_secs(210);

// how long fprintd gets to answer a call, it hangs when the reader does
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

// how long after an error or a wake the reader is left alone, a USB one can take a while to come back
const SETTLE_FOR: Duration = Duration::from_millis(500);

// how long a wake may take, not counting the sleep itself, before it's taken as missed
const WAKE_WITHIN: Duration = Duration::from_secs(30);

// how long without input until the reader rests, well under the 3 minutes it can listen
const REST_AFTER: Duration = Duration::from_secs(60);

// how long "not recognised" or "try again" stays up
const MESSAGE_FOR: Duration = Duration::from_secs(2);

// rejected fingers per lock, each one another draw against the matcher
const MAX_MISSES: u32 = 5;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

pub(super) fn rest_when_idle() -> Option<IdleTimeout> {
    ENABLED.load(Ordering::Relaxed).then_some(IdleTimeout {
        after: REST_AFTER,
        idle: rest,
        resumed: back,
    })
}

// whether an answer for `round` still belongs to the lock that's on
pub(super) fn current(round: u64) -> bool {
    ON.load(Ordering::SeqCst) && ROUND.load(Ordering::SeqCst) == round
}

fn spent() -> bool {
    MISSES.load(Ordering::SeqCst) >= MAX_MISSES
}

fn cooling() -> bool {
    lock(&COOL_UNTIL).is_some_and(|until| Instant::now() < until)
}

fn wanted(round: u64) -> bool {
    current(round) && !spent() && !cooling() && !AWAY.load(Ordering::SeqCst)
}

// claims the reader for a new lock, unless fingerprints are off
pub(super) fn begin() {
    ROUND.fetch_add(1, Ordering::SeqCst);

    MISSES.store(0, Ordering::SeqCst);

    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }

    ON.store(true, Ordering::SeqCst);

    watch();

    listen(0);
}

// listens for the lock that's on, unless it already does. fprintd may have to start first, so it's on a thread
fn listen(missing: u32) {
    thread::spawn(move || {
        let _working = lock(&WORKING);

        if lock(&CLAIMED).is_none() {
            keep_trying(ROUND.load(Ordering::SeqCst), missing);
        }
    });
}

pub(super) fn end() {
    ON.store(false, Ordering::SeqCst);
    ROUND.fetch_add(1, Ordering::SeqCst);

    let claim = lock(&CLAIMED).take();

    if let Some(claim) = claim {
        give_back_later(claim);
    }
}

/*
 * claims the reader for `round` and starts listening. a busy or broken reader is tried again while the lock lasts,
 * a missing one only `missing` more times. call it holding WORKING
 */
fn keep_trying(round: u64, mut missing: u32) {
    while wanted(round) {
        match claim(round) {
            Ok(true) => {
                if lock(&CLAIMED).is_some() {
                    Lock::fingerprint_changed(round, Fingerprint::Listening);

                    return;
                }
            }
            Ok(false) if missing == 0 => {
                Lock::fingerprint_changed(round, Fingerprint::Unavailable);

                return;
            }
            Ok(false) => {
                missing -= 1;

                Lock::fingerprint_changed(round, Fingerprint::Unavailable);

                thread::sleep(RETRY_AFTER);
            }
            Err(_) => {
                Lock::fingerprint_changed(round, Fingerprint::Unavailable);

                thread::sleep(RETRY_AFTER);
            }
        }
    }

    show_waiting(round);
}

fn show_waiting(round: u64) {
    if spent() {
        return;
    }

    let state = if AWAY.load(Ordering::SeqCst) {
        Fingerprint::Resting
    } else {
        Fingerprint::Unavailable
    };

    Lock::fingerprint_changed(round, state);
}

// both run on the event loop, whether or not the session is locked
fn rest() {
    AWAY.store(true, Ordering::SeqCst);

    if !ON.load(Ordering::SeqCst) {
        return;
    }

    thread::spawn(|| {
        let _working = lock(&WORKING);

        // input came back while this waited
        if !AWAY.load(Ordering::SeqCst) {
            return;
        }

        let_go();

        show_waiting(ROUND.load(Ordering::SeqCst));
    });
}

fn back() {
    AWAY.store(false, Ordering::SeqCst);

    if ON.load(Ordering::SeqCst) {
        listen(0);
    }
}

// claims the reader again after a reader error, a wake from sleep, or fprintd starting over
fn restart() {
    if !ON.load(Ordering::SeqCst) || spent() {
        return;
    }

    let round = ROUND.load(Ordering::SeqCst);
    let asked = Instant::now();

    thread::spawn(move || {
        let _working = lock(&WORKING);

        // a lock that came since claims the reader itself
        if !current(round) {
            return;
        }

        // an earlier restart that waited out the sleep has just done this
        if lock(&CLAIMED)
            .as_ref()
            .is_some_and(|claim| claim.since > asked)
        {
            return;
        }

        // the error may be fprintd going to sleep, which is known by the end of this
        thread::sleep(SETTLE_FOR);

        let_go();

        keep_trying(round, 10);
    });
}

// gives the reader back until it has cooled, then listens again for whichever lock is on
fn cool() {
    let until = Instant::now() + COOL_FOR;

    *lock(&COOL_UNTIL) = Some(until);

    thread::spawn(move || {
        {
            let _working = lock(&WORKING);

            // a wake from sleep called it off
            if !cooling() {
                return;
            }

            thread::sleep(SETTLE_FOR);

            let_go();

            show_waiting(ROUND.load(Ordering::SeqCst));
        }

        thread::sleep(until.saturating_duration_since(Instant::now()));

        // called off, or a later error started the wait over
        if *lock(&COOL_UNTIL) == Some(until) {
            listen(10);
        }
    });
}

fn failed_again() -> bool {
    let now = Instant::now();

    lock(&FAILED_AT)
        .replace(now)
        .is_some_and(|last| now.duration_since(last) < AGAIN_WITHIN)
}

// call it holding WORKING
fn let_go() {
    let claim = lock(&CLAIMED).take();

    if let Some(claim) = claim {
        give_back(&claim);
    }
}

// for a claim already taken out of CLAIMED, without waiting for fprintd
fn give_back_later(claim: Claim) {
    thread::spawn(move || {
        let _working = lock(&WORKING);

        // a new lock may have claimed the reader first, and it's the same one to fprintd
        if lock(&CLAIMED).is_none() {
            give_back(&claim);
        }
    });
}

fn give_back(claim: &Claim) {
    let _ = call(&claim.device, DEVICE, "VerifyStop");
    let _ = call(&claim.device, DEVICE, "Release");
}

fn system() -> zbus::Result<&'static Connection> {
    Bus::system().connection().ok_or(zbus::Error::Unsupported)
}

fn call(path: &str, interface: &str, method: &str) -> zbus::Result<Message> {
    let connection = system()?.inner();

    in_time(connection.call_method(Some(NAME), path, Some(interface), method, &()))
}

fn call_with(path: &str, interface: &str, method: &str, argument: &str) -> zbus::Result<Message> {
    let connection = system()?.inner();

    in_time(connection.call_method(Some(NAME), path, Some(interface), method, &(argument,)))
}

// never call it on the main thread
fn wait_awake() {
    let asleep = lock(&ASLEEP);

    if !*asleep {
        return;
    }

    let (mut asleep, _) = WOKEN
        .wait_timeout_while(asleep, WAKE_WITHIN, |asleep| *asleep)
        .unwrap_or_else(PoisonError::into_inner);

    // a missed wake holds up one call, not each one after it
    *asleep = false;

    drop(asleep);

    thread::sleep(SETTLE_FOR);
}

// zbus waits forever, and a timeout of its own would be for every service on the connection
fn in_time(call: impl Future<Output = zbus::Result<Message>>) -> zbus::Result<Message> {
    wait_awake();

    let late = async {
        Timer::after(ANSWER_WITHIN).await;

        Err(io::Error::from(io::ErrorKind::TimedOut).into())
    };

    async_io::block_on(call.or(late))
}

// the reader, or None without fprintd, a reader or an enrolled finger
fn reader() -> Option<(String, String)> {
    let device: OwnedObjectPath = call(MANAGER_PATH, MANAGER, "GetDefaultDevice")
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    let device = device.to_string();

    // "" is this user. no enrolled fingers is an error, not an empty list
    let fingers: Vec<String> = call_with(&device, DEVICE, "ListEnrolledFingers", "")
        .ok()?
        .body()
        .deserialize()
        .ok()?;

    if fingers.is_empty() {
        return None;
    }

    let owner: String = system()
        .ok()?
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &(NAME,),
        )
        .ok()?
        .body()
        .deserialize()
        .ok()?;

    Some((owner, device))
}

// false with nothing to listen with, an error when the reader is worth another try
fn claim(round: u64) -> zbus::Result<bool> {
    let Some((owner, device)) = reader() else {
        return Ok(false);
    };

    if let Err(error) = call_with(&device, DEVICE, "Claim", "") {
        // one that only came too late would keep the reader from every later try
        let _ = call(&device, DEVICE, "Release");

        return Err(error);
    }

    {
        let mut claimed = lock(&CLAIMED);

        // the lock ended, or used up its tries, while this was on its way
        if !wanted(round) {
            drop(claimed);

            let _ = call(&device, DEVICE, "Release");

            return Ok(true);
        }

        *claimed = Some(Claim {
            round,
            owner,
            device: device.clone(),
            since: Instant::now(),
        });
    }

    if let Err(error) = call_with(&device, DEVICE, "VerifyStart", "any") {
        let_go();

        return Err(error);
    }

    Ok(true)
}

// each watched again if its bus connection drops
fn watch() {
    WATCHING.call_once(|| {
        // made here, before the first verify starts, so its answer can't slip past
        let first = Bus::system().signals(DEVICE, "VerifyStatus");

        thread::spawn(move || {
            let mut signals = Some(first);

            loop {
                for signal in signals
                    .take()
                    .unwrap_or_else(|| Bus::system().signals(DEVICE, "VerifyStatus"))
                {
                    verified(&signal);
                }

                thread::sleep(RETRY_AFTER);
            }
        });

        thread::spawn(|| {
            loop {
                for signal in
                    Bus::system().signals("org.freedesktop.login1.Manager", "PrepareForSleep")
                {
                    let going_to_sleep = signal.arguments().first().is_some_and(crate::Value::bool);

                    *lock(&ASLEEP) = going_to_sleep;

                    if !going_to_sleep {
                        woke();
                    }
                }

                thread::sleep(RETRY_AFTER);
            }
        });

        thread::spawn(|| {
            loop {
                for signal in Bus::system().signals("org.freedesktop.DBus", "NameOwnerChanged") {
                    owner_changed(&signal);
                }

                thread::sleep(RETRY_AFTER);
            }
        });
    });
}

// someone woke it, and errors from before the sleep say nothing about the reader now
fn woke() {
    WOKEN.notify_all();

    AWAY.store(false, Ordering::SeqCst);

    *lock(&FAILED_AT) = None;
    *lock(&COOL_UNTIL) = None;

    restart();
}

// NameOwnerChanged(name, old owner, new owner), from the bus itself
fn owner_changed(signal: &Signal) {
    let arguments = signal.arguments();

    if signal.sender() != "org.freedesktop.DBus"
        || arguments.first().map_or("", crate::Value::text) != NAME
    {
        return;
    }

    let new_owner = arguments.get(2).map_or("", crate::Value::text);

    let ours = lock(&CLAIMED)
        .as_ref()
        .is_some_and(|claim| claim.owner != new_owner);

    if ours {
        lock(&CLAIMED).take();

        restart();
    }
}

// VerifyStatus(result, done)
fn verified(signal: &Signal) {
    let result = signal.arguments().first().map_or("", crate::Value::text);

    let (round, device, last) = {
        let mut claimed = lock(&CLAIMED);

        let Some(claim) = claimed.as_ref() else {
            return;
        };

        // anyone can send a signal with this name: only fprintd, about our reader, counts
        if signal.sender() != claim.owner || signal.path() != claim.device {
            return;
        }

        let (round, device) = (claim.round, claim.device.clone());

        // counted under CLAIMED, so no new claim slips in after the last try
        let last = result == "verify-no-match"
            && current(round)
            && MISSES.fetch_add(1, Ordering::SeqCst) + 1 >= MAX_MISSES;

        (round, device, if last { claimed.take() } else { None })
    };

    match result {
        "verify-match" => Lock::fingerprint_matched(round),

        // the last try: only the password unlocks this lock now
        "verify-no-match" if let Some(claim) = last => {
            Lock::fingerprint_changed(round, Fingerprint::TooManyTries);

            give_back_later(claim);
        }

        // fprintd stops after an answer, so it's asked to listen again
        "verify-no-match" => {
            Lock::fingerprint_changed(round, Fingerprint::NoMatch);

            thread::spawn(move || {
                let listening = {
                    let _working = lock(&WORKING);

                    if !current(round) {
                        return;
                    }

                    let _ = call(&device, DEVICE, "VerifyStop");

                    !current(round) || call_with(&device, DEVICE, "VerifyStart", "any").is_ok()
                };

                // the reader didn't start again, so it's claimed again rather than shown as listening
                if !listening {
                    restart();

                    return;
                }

                settle(round, Fingerprint::NoMatch);
            });
        }

        // a poor scan, fprintd keeps listening
        "verify-retry-scan"
        | "verify-swipe-too-short"
        | "verify-finger-not-centered"
        | "verify-remove-and-retry" => {
            Lock::fingerprint_changed(round, Fingerprint::Retry);

            thread::spawn(move || settle(round, Fingerprint::Retry));
        }

        // the reader went away or broke, it's tried again at once and then only after it has cooled
        _ => {
            Lock::fingerprint_changed(round, Fingerprint::Unavailable);

            if failed_again() {
                cool();
            } else {
                restart();
            }
        }
    }
}

// back to listening after a moment, unless something newer replaced the message
fn settle(round: u64, shown: Fingerprint) {
    thread::sleep(MESSAGE_FOR);

    Lock::fingerprint_settled(round, shown);
}
