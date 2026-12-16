//! Tracks cockpit output ownership for the lifetime of one Wayland connection.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};

#[derive(Debug)]
struct Output {
    generation: u64,
    name: Option<String>,
}

#[derive(Debug)]
struct Reservation {
    name: String,
    generation: u64,
    removals: u64,
}

#[derive(Debug, Default)]
struct Lifetimes {
    outputs: HashMap<u32, Output>,
    owned: HashMap<String, u64>,
    generation: u64,
    removals: u64,
    reservation: Option<Reservation>,
    damaged: bool,
}

impl Lifetimes {
    fn added(&mut self, global: u32) -> u64 {
        self.generation += 1;
        let old = self.outputs.insert(
            global,
            Output {
                generation: self.generation,
                name: None,
            },
        );
        self.damaged |= old.is_some();
        self.generation
    }

    fn removed(&mut self, global: u32) {
        if self.outputs.remove(&global).is_some() {
            self.removals += 1;
        }
    }

    fn named(&mut self, global: u32, generation: u64, name: String) {
        if let Some(output) = self.outputs.get_mut(&global)
            && output.generation == generation
        {
            self.damaged |= output
                .name
                .as_ref()
                .is_some_and(|previous| *previous != name);
            output.name = Some(name);
        }
    }

    fn lookup(&self, name: &str) -> Result<Option<u64>, ()> {
        if self.damaged || self.outputs.values().any(|output| output.name.is_none()) {
            return Err(());
        }
        let mut matches = self
            .outputs
            .values()
            .filter(|output| output.name.as_deref() == Some(name));
        let found = matches.next().map(|output| output.generation);
        if matches.next().is_some() {
            Err(())
        } else {
            Ok(found)
        }
    }

    fn check(&self, name: &str) -> &'static str {
        let Some(&generation) = self.owned.get(name) else {
            return "unknown";
        };
        match self.lookup(name) {
            Ok(Some(current)) if current == generation => "owned",
            Ok(Some(_)) => "changed",
            Ok(None) => "absent",
            Err(()) => "unknown",
        }
    }

    fn command(&mut self, command: &str, name: &str) -> &'static str {
        if command == "check" {
            return self.check(name);
        }
        let Ok(current) = self.lookup(name) else {
            return "unknown";
        };
        match command {
            "claim-physical" if !self.owned.contains_key(name) => {
                let Some(generation) = current else {
                    return "unknown";
                };
                self.owned.insert(name.to_owned(), generation);
                "owned"
            }
            "claim-physical" => self.check(name),
            "prepare"
                if current.is_none()
                    && self.reservation.is_none()
                    && !self.owned.contains_key(name) =>
            {
                self.reservation = Some(Reservation {
                    name: name.to_owned(),
                    generation: self.generation,
                    removals: self.removals,
                });
                "prepared"
            }
            "claim-created" => {
                if let (Some(reserved), Some(generation)) = (self.reservation.as_ref(), current)
                    && reserved.name == name
                    && generation > reserved.generation
                    && self.removals == reserved.removals
                {
                    self.owned.insert(name.to_owned(), generation);
                    self.reservation = None;
                    "owned"
                } else {
                    "unknown"
                }
            }
            "cancel" if current.is_none() => {
                if self.reservation.as_ref().is_some_and(|reserved| {
                    reserved.name == name
                        && self.generation == reserved.generation
                        && self.removals == reserved.removals
                }) {
                    self.reservation = None;
                    "canceled"
                } else {
                    "unknown"
                }
            }
            _ => "unknown",
        }
    }
}

#[derive(Default)]
struct Registry {
    lifetimes: Lifetimes,
    proxies: HashMap<u32, wl_output::WlOutput>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Registry {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == wl_output::WlOutput::interface().name => {
                let generation = state.lifetimes.added(name);
                if version >= 4 {
                    let proxy = registry.bind(name, 4, qh, (name, generation));
                    state.proxies.insert(name, proxy);
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.lifetimes.removed(name);
                if let Some(proxy) = state.proxies.remove(&name) {
                    proxy.release();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, (u32, u64)> for Registry {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        &(global, generation): &(u32, u64),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.lifetimes.named(global, generation, name);
        }
    }
}

/// Serve ownership checks against the original registry connection, with no reconnect path.
pub fn serve(path: &Path, ready: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let epoch = std::env::var("INVOCATION_ID").map_err(io::Error::other)?;
    if epoch.len() != 32 || !epoch.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing ownership service invocation",
        ));
    }
    let display = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing compositor socket name",
        )
    })?);
    let socket = if display.is_absolute() {
        display
    } else {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing compositor runtime directory",
            )
        })?;
        PathBuf::from(runtime).join(display)
    };
    let conn = Connection::from_socket(UnixStream::connect(socket)?).map_err(io::Error::other)?;
    let mut queue = conn.new_event_queue::<Registry>();
    let _registry = conn.display().get_registry(&queue.handle(), ());
    let mut state = Registry::default();
    // The second sync collects names from binds dispatched during the first sync.
    queue.roundtrip(&mut state).map_err(io::Error::other)?;
    queue.roundtrip(&mut state).map_err(io::Error::other)?;
    let listener = UnixListener::bind(path)?;
    ready()?;

    for connection in listener.incoming() {
        let mut stream = connection?;
        let timeout = Some(Duration::from_secs(2));
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
        let mut line = String::new();
        if BufReader::new(&stream)
            .take(512)
            .read_line(&mut line)
            .is_err()
            || !line.ends_with('\n')
        {
            continue;
        }
        if let Err(error) = queue
            .roundtrip(&mut state)
            .and_then(|_| queue.roundtrip(&mut state))
        {
            let _ = writeln!(stream, "unknown");
            return Err(io::Error::other(error));
        }
        let fields: Vec<_> = line.split_whitespace().collect();
        let reply = match fields.as_slice() {
            ["hello"] => epoch.as_str(),
            [command, requested, name] if *requested == epoch => {
                state.lifetimes.command(command, name)
            }
            _ => "unknown",
        };
        let _ = writeln!(stream, "{reply}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(state: &mut Lifetimes, global: u32, name: &str) {
        let generation = state.added(global);
        state.named(global, generation, name.to_owned());
    }

    #[test]
    fn same_name_and_reused_global_number_are_a_different_lifetime() {
        let mut state = Lifetimes::default();
        assert_eq!(state.command("prepare", "side"), "prepared");
        add(&mut state, 41, "side");
        assert_eq!(state.command("claim-created", "side"), "owned");
        state.removed(41);
        assert_eq!(state.check("side"), "absent");
        add(&mut state, 41, "side");
        assert_eq!(state.check("side"), "changed");
    }

    #[test]
    fn an_unproven_registry_or_an_interrupted_claim_cannot_be_adopted() {
        let mut state = Lifetimes::default();
        add(&mut state, 5, "physical");
        assert_eq!(state.command("claim-physical", "physical"), "owned");
        assert_eq!(state.command("prepare", "side"), "prepared");
        state.removed(5);
        add(&mut state, 5, "physical");
        assert_eq!(state.command("claim-physical", "physical"), "changed");
        add(&mut state, 6, "side");
        assert_eq!(state.command("claim-created", "side"), "unknown");
        assert_eq!(Lifetimes::default().check("physical"), "unknown");
    }

    #[test]
    fn rejected_creation_can_be_discarded_only_without_an_output_transition() {
        let mut state = Lifetimes::default();
        assert_eq!(state.command("prepare", "side"), "prepared");
        assert_eq!(state.command("cancel", "side"), "canceled");
        assert_eq!(state.command("prepare", "side"), "prepared");
        add(&mut state, 41, "side");
        state.removed(41);
        assert_eq!(state.command("cancel", "side"), "unknown");
    }
}
