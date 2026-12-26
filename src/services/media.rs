mod mpris;
mod player;

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use crate::Service;
use crate::services::worker;

pub use player::MediaPlayer;

// players don't announce the position while a track plays, so it is read this often
const TICK: Duration = Duration::from_secs(1);

// a new track comes as a few signals at once, which are read together
const SETTLE: Duration = Duration::from_millis(50);

// how long a lost bus is left before the players are watched again
const REWATCH: Duration = Duration::from_secs(5);

#[derive(Clone, Default, PartialEq)]
pub struct Media {
    players: Vec<MediaPlayer>,

    // the player the single-player methods show and control
    active: Option<usize>,
}

/*
 * players announce everything but the position, so the
 * thread sleeps until one does, unless a track is playing
 */
impl Service for Media {
    fn new() -> Self {
        Self::fetch(None)
    }

    // players are asked outside the lock, so a slow one never holds up a frame
    fn listen() {
        let mut changes = mpris::watch();
        let mut fresh = Self::fetch(None);

        let mut fetched = Instant::now();
        let mut wait = SETTLE;

        loop {
            if *Self::read() != fresh {
                *Self::write() = fresh.clone();
            }

            match next(&changes, fresh.any_playing()) {
                Ok(()) => {
                    // a live stream can announce its growing length ten times a second
                    wait = if fetched.elapsed() < TICK {
                        TICK.min(wait * 2)
                    } else {
                        SETTLE
                    };

                    thread::sleep(wait);

                    while changes.try_recv().is_ok() {}

                    fresh = Self::fetch(fresh.active_name());
                    fetched = Instant::now();
                }

                Err(RecvTimeoutError::Timeout) => fresh.tick(),

                Err(RecvTimeoutError::Disconnected) => {
                    thread::sleep(REWATCH);

                    changes = mpris::watch();
                    fresh = Self::fetch(fresh.active_name());
                }
            }
        }
    }
}

// the next change, or a timeout when a playing track's position is due
fn next(changes: &Receiver<()>, playing: bool) -> Result<(), RecvTimeoutError> {
    if playing {
        return changes.recv_timeout(TICK);
    }

    changes.recv().map_err(|_| RecvTimeoutError::Disconnected)
}

impl Media {
    // every open player, in the same order every time
    pub fn players(&self) -> &[MediaPlayer] {
        &self.players
    }

    // the one playing, or the one shown last, or the first; none when no player is open
    pub fn active(&self) -> Option<&MediaPlayer> {
        self.players.get(self.active?)
    }

    // empty when no player is open
    pub fn title(&self) -> &str {
        self.active().map_or("", MediaPlayer::title)
    }

    pub fn artist(&self) -> &str {
        self.active().map_or("", MediaPlayer::artist)
    }

    // usually a file:// or https:// link to the cover
    pub fn art_url(&self) -> &str {
        self.active().map_or("", MediaPlayer::art_url)
    }

    pub fn playing(&self) -> bool {
        self.active().is_some_and(MediaPlayer::playing)
    }

    pub fn position(&self) -> Duration {
        self.active().map_or(Duration::ZERO, MediaPlayer::position)
    }

    pub fn length(&self) -> Duration {
        self.active().map_or(Duration::ZERO, MediaPlayer::length)
    }

    pub fn play_pause() {
        send_to_active("PlayPause");
    }

    pub fn next() {
        send_to_active("Next");
    }

    pub fn previous() {
        send_to_active("Previous");
    }

    // every open player read from scratch, keeping the active one when it can
    fn fetch(before: Option<&str>) -> Self {
        let mut media = Self::default();

        for name in mpris::names() {
            media.players.push(MediaPlayer::read(&name));
        }

        media.active = media.choose_active(before);

        media
    }

    // only the playing ones have moved
    fn tick(&mut self) {
        for player in &mut self.players {
            if player.playing {
                player.refresh();
            }
        }

        self.active = self.choose_active(self.active_name());
    }

    fn any_playing(&self) -> bool {
        self.players.iter().any(MediaPlayer::playing)
    }

    fn active_name(&self) -> Option<&str> {
        self.active().map(|player| player.name.as_str())
    }

    // a paused player stays active, so pausing doesn't make the bar jump to another one
    fn choose_active(&self, before: Option<&str>) -> Option<usize> {
        if let Some(playing) = self.players.iter().position(MediaPlayer::playing) {
            return Some(playing);
        }

        if let Some(before) = before
            && let Some(kept) = self.players.iter().position(|player| player.name == before)
        {
            return Some(kept);
        }

        if self.players.is_empty() {
            return None;
        }

        Some(0)
    }
}

fn send_to_active(method: &'static str) {
    worker::run(move || {
        // the name is copied out, so the lock is let go before waiting on the player
        let name = Media::read().active().map(|player| player.name.clone());

        // with no player open there is nothing to control
        let Some(name) = name else {
            return;
        };

        mpris::send(&name, method);
    });
}
