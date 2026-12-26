use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use zbus::blocking::{Connection, MessageIterator};
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::{MatchRule, Message};

use super::{Argument, Value, convert};

/*
 * one connection per bus for the whole program, every service thread shares
 * it; none when the bus could not be reached, and then every call answers with
 * nothing. it is tried once, so a bus that starts later needs a restart
 */
static SESSION: Slot = Slot::new("session", Connection::session);

static SYSTEM: Slot = Slot::new("system", Connection::system);

// the last connection that said why it stopped, as every stream on it hears the same reason
static REPORTED: AtomicUsize = AtomicUsize::new(0);

// how long a stream waits for a new connection before it tries to open one again
const FOLLOW_DELAY: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
pub struct Bus {
    slot: &'static Slot,
}

struct Slot {
    name: &'static str,

    open: fn() -> zbus::Result<Connection>,

    // empty until it is first needed, and then the connection, or none without a bus
    current: Mutex<Option<Option<&'static Connection>>>,

    // a new connection was opened after the old one stopped
    reopened: Condvar,

    // asked for again on a new connection
    owned: Mutex<Vec<String>>,
}

pub(crate) type Stream = Option<(&'static Connection, MessageIterator)>;

impl Slot {
    const fn new(name: &'static str, open: fn() -> zbus::Result<Connection>) -> Self {
        Self {
            name,
            open,
            current: Mutex::new(None),
            reopened: Condvar::new(),
            owned: Mutex::new(Vec::new()),
        }
    }

    /*
     * zbus stops reading a connection for good when one message fails to read, and
     * every stream on it ends. a new one is opened then, and the old one closed, so
     * the bus lets go of its names; without a bus it is tried again on the next call
     */
    fn connection(&self) -> Option<&'static Connection> {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);

        let connection = (*current.get_or_insert_with(|| (self.open)().ok().map(keep)))?;

        if !connection.is_closed() {
            return Some(connection);
        }

        let Ok(fresh) = (self.open)() else {
            return Some(connection);
        };

        let fresh = keep(fresh);

        let _ = connection.clone().close();

        let owned = self.owned.lock().unwrap_or_else(PoisonError::into_inner);

        // queued behind the old connection until the bus has seen it go
        for name in owned.iter() {
            let _ = fresh.request_name(name.as_str());
        }

        drop(owned);

        eprintln!("amane: opened the {} bus again", self.name);

        *current = Some(Some(fresh));

        self.reopened.notify_all();

        Some(fresh)
    }

    // until there is another connection than the one that ended, or the delay is over
    fn wait_past(&self, ended: &'static Connection) {
        let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);

        let _ = self
            .reopened
            .wait_timeout_while(current, FOLLOW_DELAY, |current| {
                current.flatten().is_some_and(|open| ptr::eq(open, ended))
            });
    }
}

// a Method or stream made before may still point at a connection, so none is ever freed
fn keep(connection: Connection) -> &'static Connection {
    Box::leak(Box::new(connection))
}

impl Bus {
    // the user's own programs: media players, notifications, the tray
    pub fn session() -> Self {
        Self { slot: &SESSION }
    }

    // programs shared by every user: NetworkManager, UPower, logind
    pub fn system() -> Self {
        Self { slot: &SYSTEM }
    }

    pub(crate) fn connection(&self) -> Option<&'static Connection> {
        self.slot.connection()
    }

    // the messages that match, on the connection open now
    pub(crate) fn subscribe(&self, rule: &MatchRule<'static>) -> Stream {
        let connection = self.connection()?;

        let messages = MessageIterator::for_match_rule(rule.clone(), connection, None).ok()?;

        Some((connection, messages))
    }

    /*
     * the next message on a stream, which follows the bus onto a new connection
     * once the old one stopped; none only without a bus. zbus hands every stream
     * the reason it stopped reading as its last message
     */
    pub(crate) fn next_message(
        &self,
        rule: &MatchRule<'static>,
        stream: &mut Stream,
    ) -> Option<(&'static Connection, Message)> {
        let mut followed = false;

        loop {
            let (connection, messages) = stream.as_mut()?;

            match messages.next() {
                Some(Ok(message)) => return Some((*connection, message)),

                Some(Err(error)) => {
                    let address = *connection as *const Connection as usize;

                    if REPORTED.swap(address, Ordering::Relaxed) != address {
                        eprintln!(
                            "amane: the {} bus connection stopped: {error}",
                            self.slot.name
                        );
                    }
                }

                // the ended stream stays until a new one can be made, and ends again at once
                None => {
                    // as soon as it can, nobody answers a call to an owned name until then
                    if followed {
                        self.slot.wait_past(connection);
                    }

                    followed = true;

                    if let Some(fresh) = self.subscribe(rule) {
                        *stream = Some(fresh);
                    }
                }
            }
        }
    }

    /*
     * a failed call gives Value::Nothing instead of panicking,
     * because a player or network service that is not running is normal
     */
    pub fn call(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        method: &str,
        arguments: &[Argument],
    ) -> Value {
        let Some(connection) = self.connection() else {
            return Value::Nothing;
        };

        let reply = if arguments.is_empty() {
            connection.call_method(Some(destination), path, Some(interface), method, &())
        } else {
            let body = convert::body(arguments);

            connection.call_method(Some(destination), path, Some(interface), method, &body)
        };

        let Ok(reply) = reply else {
            return Value::Nothing;
        };

        let mut values = convert::arguments(&reply);

        // most methods answer with one value, so it comes back on its own
        match values.len() {
            0 => Value::Nothing,
            1 => values.remove(0),
            _ => Value::List(values),
        }
    }

    pub fn property(&self, destination: &str, path: &str, interface: &str, name: &str) -> Value {
        let arguments = [Argument::from(interface), Argument::from(name)];

        self.call(
            destination,
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            &arguments,
        )
    }

    // false only when the program answers that nothing, or not this interface, is there: a slow one isn't gone
    pub(crate) fn has_object(&self, destination: &str, path: &str, interface: &str) -> bool {
        let Some(connection) = self.connection() else {
            return true;
        };

        let properties = Some("org.freedesktop.DBus.Properties");

        let reply =
            connection.call_method(Some(destination), path, properties, "GetAll", &interface);

        !matches!(
            reply,
            Err(zbus::Error::MethodError(name, ..)) if matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.UnknownObject" | "org.freedesktop.DBus.Error.UnknownInterface"
            )
        )
    }

    pub fn set_property(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        name: &str,
        value: Argument,
    ) {
        // a property can be of any kind, so the new value travels as a variant
        let arguments = [
            Argument::from(interface),
            Argument::from(name),
            Argument::Variant(Box::new(value)),
        ];

        self.call(
            destination,
            path,
            "org.freedesktop.DBus.Properties",
            "Set",
            &arguments,
        );
    }

    // sent to everyone watching, and a failed send only means nobody hears it
    pub fn emit(&self, path: &str, interface: &str, name: &str, arguments: &[Argument]) {
        let Some(connection) = self.connection() else {
            return;
        };

        if arguments.is_empty() {
            let _ = connection.emit_signal(None::<&str>, path, interface, name, &());

            return;
        }

        let body = convert::body(arguments);

        let _ = connection.emit_signal(None::<&str>, path, interface, name, &body);
    }

    // false when another program already owns the name, amane never takes it from them
    pub fn own(&self, name: &str) -> bool {
        let Some(connection) = self.connection() else {
            return false;
        };

        let flags = RequestNameFlags::DoNotQueue.into();

        let reply = connection.request_name_with_flags(name, flags);

        let owned = matches!(
            reply,
            Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner)
        );

        let mut names = self
            .slot
            .owned
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if owned && !names.iter().any(|known| known == name) {
            names.push(String::from(name));
        }

        owned
    }
}
