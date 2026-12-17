use std::thread;

use zbus::blocking::Connection;
use zbus::message::Type;
use zbus::{MatchRule, Message};

use super::bus::Stream;
use super::{Argument, Bus, Value, convert};

// a call another program made to amane, waiting for its answer
pub struct Method {
    pub(crate) connection: &'static Connection,

    pub(crate) message: Message,

    pub(crate) name: String,

    pub(crate) sender: String,

    pub(crate) arguments: Vec<Value>,
}

// empty when the bus could not be reached
pub struct Methods {
    bus: Bus,

    rule: MatchRule<'static>,

    stream: Stream,
}

impl Method {
    pub fn name(&self) -> &str {
        &self.name
    }

    // the caller's unique name, like ":1.42", which a call always carries
    pub fn sender(&self) -> &str {
        &self.sender
    }

    pub fn arguments(&self) -> &[Value] {
        &self.arguments
    }

    // a failed reply means the caller already left, so there is nobody to tell
    pub fn reply(&self, arguments: &[Argument]) {
        let header = self.message.header();

        if arguments.is_empty() {
            let _ = self.connection.reply(&header, &());

            return;
        }

        let body = convert::body(arguments);

        let _ = self.connection.reply(&header, &body);
    }

    // refuses the call with a D-Bus error name, like "org.bluez.Error.Rejected", and a message
    pub fn reply_error(&self, name: &str, message: &str) {
        let header = self.message.header();

        if self
            .connection
            .reply_error(&header, name, &message)
            .is_err()
        {
            let _ =
                self.connection
                    .reply_error(&header, "org.freedesktop.DBus.Error.Failed", &message);
        }
    }
}

impl Bus {
    /*
     * waits for each call to this path and interface,
     * so call it from a service thread, and before own(),
     * so the first calls are not missed
     */
    pub fn methods(&self, path: &str, interface: &str) -> Methods {
        let rule = MatchRule::builder()
            .msg_type(Type::MethodCall)
            .path(path)
            .expect("failed to watch method calls: bad path")
            .interface(interface)
            .expect("failed to watch method calls: bad interface name")
            .build()
            .into_owned();

        Methods {
            bus: *self,
            stream: self.subscribe(&rule),
            rule,
        }
    }

    /*
     * the calls asking what the object on this path has, answered with
     * describe() once the name is owned. programs that ask before they use an
     * object, like Qt's, otherwise wait for the bus to give up: 25 seconds
     */
    pub fn introspection(&self, path: &str) -> Methods {
        self.methods(path, INTROSPECTABLE)
    }
}

const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";

const DOCTYPE: &str = "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n\"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">";

impl Methods {
    // answers each Introspect, on a thread of its own, with the object's <interface> elements
    pub fn describe(self, interfaces: &'static str) {
        thread::spawn(move || {
            for method in self {
                if method.name() != "Introspect" {
                    method
                        .reply_error("org.freedesktop.DBus.Error.UnknownMethod", "no such method");

                    continue;
                }

                let description = format!(
                    "{DOCTYPE}\n<node>\n  <interface name=\"{INTROSPECTABLE}\">\n    <method name=\"Introspect\">\n      <arg name=\"xml_data\" type=\"s\" direction=\"out\"/>\n    </method>\n  </interface>\n{interfaces}</node>\n"
                );

                method.reply(&[Argument::from(description)]);
            }
        });
    }
}

impl Iterator for Methods {
    type Item = Method;

    fn next(&mut self) -> Option<Method> {
        let (connection, message) = self.bus.next_message(&self.rule, &mut self.stream)?;

        let header = message.header();

        let name = header.member().map(|name| name.to_string());
        let sender = header.sender().map(|sender| sender.to_string());

        Some(Method {
            connection,

            name: name.unwrap_or_default(),
            sender: sender.unwrap_or_default(),
            arguments: convert::arguments(&message),

            message,
        })
    }
}
