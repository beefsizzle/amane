use zbus::MatchRule;
use zbus::match_rule::Builder;
use zbus::message::Type;

use crate::Value;

use super::bus::Stream;
use super::{Bus, convert};

#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    // the sender's unique name like :1.42, not a well-known name like org.mpris.MediaPlayer2.mpv
    pub(crate) sender: String,

    pub(crate) path: String,

    pub(crate) arguments: Vec<Value>,
}

// empty when the bus could not be reached
pub struct Signals {
    bus: Bus,

    rule: MatchRule<'static>,

    stream: Stream,
}

impl Signal {
    pub fn sender(&self) -> &str {
        &self.sender
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn arguments(&self) -> &[Value] {
        &self.arguments
    }
}

impl Bus {
    // waits for each matching signal, so call it from a service thread, not from view()
    pub fn signals(&self, interface: &str, name: &str) -> Signals {
        self.watch(rule(interface, name).build())
    }

    // the same, from one program only; the bus leaves the rest out, which matters for an interface every program has
    pub fn signals_from(&self, sender: &str, interface: &str, name: &str) -> Signals {
        let rule = rule(interface, name)
            .sender(sender)
            .expect("failed to watch signals: bad sender name")
            .build();

        self.watch(rule)
    }

    // every signal of one object path, whichever program sends it
    pub(crate) fn signals_at(&self, path: &str) -> Signals {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .path(path)
            .expect("failed to watch signals: bad path")
            .build();

        self.watch(rule)
    }

    // programs taking or giving up a bus name under this one; the bus leaves the other names out
    pub(crate) fn owners_under(&self, namespace: &str) -> Signals {
        let rule = rule("org.freedesktop.DBus", "NameOwnerChanged")
            .sender("org.freedesktop.DBus")
            .and_then(|rule| rule.arg0ns(namespace))
            .expect("failed to watch names: bad namespace")
            .build();

        self.watch(rule)
    }

    fn watch(&self, rule: MatchRule<'_>) -> Signals {
        let rule = rule.into_owned();

        Signals {
            bus: *self,
            stream: self.subscribe(&rule),
            rule,
        }
    }
}

fn rule<'a>(interface: &'a str, name: &'a str) -> Builder<'a> {
    MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(interface)
        .expect("failed to watch signals: bad interface name")
        .member(name)
        .expect("failed to watch signals: bad signal name")
}

impl Iterator for Signals {
    type Item = Signal;

    fn next(&mut self) -> Option<Signal> {
        let (_, message) = self.bus.next_message(&self.rule, &mut self.stream)?;

        let header = message.header();

        let sender = header.sender().map(|name| name.to_string());
        let path = header.path().map(|path| path.to_string());

        Some(Signal {
            sender: sender.unwrap_or_default(),
            path: path.unwrap_or_default(),

            arguments: convert::arguments(&message),
        })
    }
}
