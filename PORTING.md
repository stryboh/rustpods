# rustpods: porting rules

Faithful Rust port of EarPort's daemon (`~/src/earport/daemon`, commit 06ef75b).
C sources: `~/src/earport/daemon/src/*.c|h`, tests: `~/src/earport/daemon/tests/`.

## Architecture
- **Same structure as C**: one Rust module per C file, same name (`src/<name>.rs`).
- **GLib event loop, single thread**, exactly like C: `glib` + `gio` crates (0.22).
  Timers: `glib::timeout_add_local` / `timeout_add_seconds_local` with the SAME
  intervals as C (seconds vs milliseconds variants matter). Keep `SourceId`s and remove
  them on stop/Drop.
- **Objects**: C `Foo *foo_new(cb, user_data)` + `foo_free` → `pub struct Foo` (usually
  `Rc<RefCell<Inner>>` or `Rc<Inner>` with `Cell`/`RefCell` fields), `Foo::new(...)`, cleanup in
  `Drop`. C callback structs → a struct of `Box<dyn Fn(..)>` (or a trait). C function
  `foo_bar(foo, x)` → method `Foo::bar(&self, x)`. Keep names recognisable.
  Beware RefCell re-entrancy: never hold a borrow while calling a user callback.
- **Plain data** (`AirPodsState`, packets, configs): Rust structs/enums with the same
  field names, `#[derive(Debug, Clone, Default, PartialEq)]` where it helps.
- **D-Bus**: `gio::DBusConnection` with the SAME introspection XML, bus names, object paths,
  interfaces, error names. The public interface stays `io.github.anoryth.EarPort` so the
  Waybar glue in `~/src/earport-hyprland` keeps working unchanged.
- **Files/paths**: same as C (`$XDG_CONFIG_HOME/earport/...`, same key-file formats via
  `glib::KeyFile`), so behaviour and data match.
- **Constants, timings, thresholds, state machines**: copy exactly. Keep the C comments that
  explain *why* (they encode lessons from live tests).
- **Logging**: `log` crate. g_message→`info!`, g_warning→`warn!`, g_debug→`debug!`,
  g_critical→`error!`. Keep message texts.
- `unsafe` only for FFI (L2CAP sockets via `libc`, PipeWire, FFmpeg). Comment each block.
- HD mic is behind cargo feature `hd-mic` (default on), like meson's `-Dhd_mic`.

## Tests
- Port EVERY test case of the C test file(s) you own, 1:1 (same names, snake_case), as
  integration tests `tests/<c_test_name>.rs` (e.g. `tests/test_aap_protocol.rs`).
  Tests needing internals → `#[cfg(test)] mod tests` inside the module.
- Shared helpers live in `tests/support/` and are pulled in with
  `#[path = "support/wait.rs"] mod wait;`:
  - `wait.rs`: `wait_for(cond)` (= C `WAIT_FOR`), `run_for(ms)`.
  - `fake_bluez.rs`: port of `fake_bluez.c` (private bus via `gio::TestDBus`), owned by the bus group.
  - `fake_bluetooth.rs`: fake L2CAP transport (`fake_bluetooth.c`), owned by the link group.
    In C it replaces bluetooth.c at link time; in Rust `bluetooth` exposes a transport trait so
    aap_link can run on the fake.
- GLib tests that share global state (env vars, the default main context, a TestDBus) must not
  run concurrently: use one `#[test]` that runs the cases in sequence, or a global mutex.
- `cargo test` and `cargo clippy --all-targets` must be clean for your modules.

## Safety while developing
Never touch the real system: no real BlueZ calls, no connecting to the AirPods, don't run the
daemon against the session/system bus, don't stop/start user services (librepods is running).
Tests only use private buses (`gio::TestDBus`) and fakes.
