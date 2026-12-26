//! The connection of an `rtmp2src`, so that its reader can hang up on the gateway.
//!
//! Stopped before the gateway has answered `play`, `rtmp2src` leaves its connection, the
//! socket and itself behind for good. `gst_rtmp_connection_set_cancellable` cancels the
//! wrong object (GStreamer 1.26.2 to 1.28.10, and main), so the open request never ends.
//! It holds the source, and nothing runs it once the source has stopped. The end of the
//! connection does end it, as long as the source is still running.
//!
//! `rtmp2src` does not give out its socket. GLib announces each connection a `GSocketClient`
//! makes, together with the host name it was made for. So every line has a name of its own.
//! GLib takes any name below `.localhost` for this machine without looking it up.

use std::os::fd::{BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once, Weak};

use gst::glib::{ffi, gobject_ffi, translate::ToGlibPtr};
use gstreamer::{self as gst, glib, prelude::*};
use parking_lot::Mutex;
use rustix::net::{shutdown, Shutdown};

static LINES: Mutex<Vec<Weak<Line>>> = Mutex::new(Vec::new());

enum State {
    Free,
    /// A handle of our own, so its number cannot come to mean another file.
    Connected(OwnedFd),
    HungUp,
}

pub(super) struct Line {
    name: String,
    state: Mutex<State>,
}

impl Line {
    pub(super) fn of(source: &gst::Element) -> Arc<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        watch_connections();
        let line = Arc::new(Self {
            name: format!("rtmp-{}.localhost", NEXT.fetch_add(1, Ordering::Relaxed)),
            state: Mutex::new(State::Free),
        });
        source.set_property("host", &line.name);
        // A connection can still be made after everybody else has let go of the line. The open
        // request holds the source, and the source holds the line, which ends that one too.
        let last = Arc::clone(&line);
        source.add_weak_ref_notify(move || drop(last));
        let mut lines = LINES.lock();
        lines.retain(|line| line.strong_count() > 0);
        lines.push(Arc::downgrade(&line));
        line
    }

    /// Ends the connection, and until `free` any new one as soon as it is made.
    pub(super) fn hang_up(&self) {
        let before = std::mem::replace(&mut *self.state.lock(), State::HungUp);
        if let State::Connected(socket) = before {
            // Fails only if the gateway has ended it already.
            let _ended = shutdown(socket, Shutdown::Both);
        }
    }

    /// Lets go of the connection without ending it, and takes the next one.
    pub(super) fn free(&self) {
        *self.state.lock() = State::Free;
    }

    fn connected(&self, socket: BorrowedFd<'_>) {
        let mut state = self.state.lock();
        match socket.try_clone_to_owned() {
            Ok(ours) if !matches!(*state, State::HungUp) => *state = State::Connected(ours),
            // Without a handle nobody could end it later.
            _ => {
                let _ended = shutdown(socket, Shutdown::Both);
            }
        }
    }
}

fn watch_connections() {
    static WATCH: Once = Once::new();
    // SAFETY: the class is never released, so the signal stays valid. `announced` has the
    // signature of an emission hook and takes no data.
    WATCH.call_once(|| unsafe {
        let client = gio_sys::g_socket_client_get_type();
        gobject_ffi::g_type_class_ref(client);
        let event = gobject_ffi::g_signal_lookup(c"event".as_ptr(), client);
        gobject_ffi::g_signal_add_emission_hook(
            event,
            0,
            Some(announced),
            std::ptr::null_mut(),
            None,
        );
    });
}

/// `GSocketClient::event`, on the thread that connects.
unsafe extern "C" fn announced(
    _hint: *mut gobject_ffi::GSignalInvocationHint,
    count: std::ffi::c_uint,
    values: *const gobject_ffi::GValue,
    _data: ffi::gpointer,
) -> ffi::gboolean {
    // SAFETY: GLib passes `count` values that outlive this call, and `glib::Value` is a
    // transparent `GValue`.
    let values = unsafe { std::slice::from_raw_parts(values.cast(), count as usize) };
    if let [_client, event, address, connection] = values {
        let _other = take_over(event, address, connection);
    }
    ffi::GTRUE
}

/// `None` for every connection that is not a line's.
fn take_over(event: &glib::Value, address: &glib::Value, connection: &glib::Value) -> Option<()> {
    // SAFETY: the first argument of the signal is a `GSocketClientEvent`.
    let event = unsafe { gobject_ffi::g_value_get_enum(event.to_glib_none().0) };
    if event != gio_sys::G_SOCKET_CLIENT_CONNECTED {
        return None;
    }
    let name = property::<Option<String>>(&address.get().ok()?, "hostname")??;
    let line = LINES
        .lock()
        .iter()
        .filter_map(Weak::upgrade)
        .find(|line| line.name == name)?;
    let socket = property::<glib::Object>(&connection.get().ok()?, "socket")?;
    let number = property::<i32>(&socket, "fd")?;
    // SAFETY: `socket` keeps the number open during this call.
    line.connected(unsafe { BorrowedFd::borrow_raw(number) });
    Some(())
}

fn property<T: for<'v> glib::value::FromValue<'v> + 'static>(
    object: &glib::Object,
    name: &str,
) -> Option<T> {
    object.find_property(name)?;
    Some(object.property(name))
}
