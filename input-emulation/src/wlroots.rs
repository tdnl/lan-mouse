use crate::error::EmulationError;

use super::{Emulation, error::WlrootsEmulationCreationError};
use async_trait::async_trait;
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use wayland_client::WEnum;
use wayland_client::backend::WaylandError;
use xkbcommon::xkb;

use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_keyboard::{self, KeymapFormat, WlKeyboard};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 as VpManager,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1 as Vp,
};

use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1 as VkManager,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1 as Vk,
};

use wayland_client::{
    Connection, Dispatch, DispatchError, EventQueue, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_seat},
};

use input_event::{Event, KeyboardEvent, PointerEvent};

use super::EmulationHandle;
use super::error::WaylandBindError;

const XKB_KEYCODE_OFFSET: u32 = 8;

/// The arguments of `zwp_virtual_keyboard_v1.modifiers`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Modifiers {
    depressed: u32,
    latched: u32,
    locked: u32,
    group: u32,
}

impl Modifiers {
    fn apply(&self, keyboard: &Vk) {
        keyboard.modifiers(self.depressed, self.latched, self.locked, self.group);
    }
}

/// Derives the modifiers from key events with the keymap of the virtual keyboard.
struct ModifierState {
    xkb_state: xkb::State,
    pressed_keys: BTreeSet<u32>,
}

// SAFETY: xkbcommon objects have no thread affinity, but their reference counts are
// not atomic. A `ModifierState` owns its context, keymap and state exclusively: they are
// created in `new` and never handed out, so all references move between threads together.
unsafe impl Send for ModifierState {}

impl ModifierState {
    fn new(keymap: &Keymap) -> Option<Self> {
        if keymap.format != u32::from(KeymapFormat::XkbV1) {
            log::warn!("unsupported keymap format: {}", keymap.format);
            return None;
        }
        // the keymap is a null terminated string
        let text = keymap.content.split(|&byte| byte == 0).next()?;
        let state = Self::from_text(String::from_utf8_lossy(text).into_owned());
        if state.is_none() {
            log::warn!("failed to compile the seat keymap: modifiers will not be tracked");
        }
        state
    }

    fn from_text(keymap: String) -> Option<Self> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(
            &context,
            keymap,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )?;
        Some(Self {
            xkb_state: xkb::State::new(&keymap),
            pressed_keys: BTreeSet::new(),
        })
    }

    /// Returns the new modifiers if the key changed them.
    fn update_key(&mut self, key: u32, pressed: bool) -> Option<Modifiers> {
        // xkbcommon counts presses, so a repeated one would need a second release
        let changed = match pressed {
            true => self.pressed_keys.insert(key),
            false => self.pressed_keys.remove(&key),
        };
        if !changed {
            return None;
        }
        let direction = match pressed {
            true => xkb::KeyDirection::Down,
            false => xkb::KeyDirection::Up,
        };
        let keycode = xkb::Keycode::new(key + XKB_KEYCODE_OFFSET);
        let changed = self.xkb_state.update_key(keycode, direction);
        if changed == 0 {
            return None;
        }
        log::trace!("key {key} changed xkb state components {changed:#x}");
        Some(self.modifiers())
    }

    fn update_modifiers(&mut self, mods: Modifiers) {
        self.xkb_state
            .update_mask(mods.depressed, mods.latched, mods.locked, 0, 0, mods.group);
    }

    /// Takes over the held keys and locks of the state for the previous keymap.
    fn restore(&mut self, previous: &Self) {
        // Held keys are pressed again instead of copying the depressed modifiers,
        // which would not be cleared when the keys are released.
        for &key in &previous.pressed_keys {
            self.update_key(key, true);
        }
        self.xkb_state.update_mask(
            self.xkb_state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            previous.xkb_state.serialize_mods(xkb::STATE_MODS_LATCHED),
            previous.xkb_state.serialize_mods(xkb::STATE_MODS_LOCKED),
            self.xkb_state.serialize_layout(xkb::STATE_LAYOUT_DEPRESSED),
            previous
                .xkb_state
                .serialize_layout(xkb::STATE_LAYOUT_LATCHED),
            previous
                .xkb_state
                .serialize_layout(xkb::STATE_LAYOUT_LOCKED),
        );
    }

    fn modifiers(&self) -> Modifiers {
        Modifiers {
            depressed: self.xkb_state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            latched: self.xkb_state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked: self.xkb_state.serialize_mods(xkb::STATE_MODS_LOCKED),
            group: self.xkb_state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        }
    }
}

/// The keymap of the seat, passed on to the virtual keyboards.
struct Keymap {
    format: u32,
    fd: File,
    size: u32,
    /// to tell whether a new keymap is different
    content: Vec<u8>,
}

impl Keymap {
    fn new(format: u32, fd: OwnedFd, size: u32) -> io::Result<Self> {
        let fd = File::from(fd);
        let mut content = vec![0; size as usize];
        // the file offset may be shared with other clients
        fd.read_exact_at(&mut content, 0)?;
        Ok(Self {
            format,
            fd,
            size,
            content,
        })
    }

    fn apply(&self, keyboard: &Vk) {
        keyboard.keymap(self.format, self.fd.as_fd(), self.size);
    }
}

/// how long to wait for the compositor to handle all requests on termination
const SYNC_TIMEOUT: Duration = Duration::from_secs(1);

struct State {
    keymap: Option<Keymap>,
    /// where the compositor announces the keymap of the seat
    keyboard: Option<WlKeyboard>,
    input_for_client: HashMap<EmulationHandle, VirtualInput>,
    seat: wl_seat::WlSeat,
    qh: QueueHandle<Self>,
    vpm: VpManager,
    vkm: VkManager,
}

// App State, implements Dispatch event handlers
pub(crate) struct WlrootsEmulation {
    last_flush_failed: bool,
    state: Arc<Mutex<State>>,
    conn: Connection,
    event_task: JoinHandle<()>,
}

impl Drop for WlrootsEmulation {
    fn drop(&mut self) {
        self.event_task.abort();
    }
}

/// Handles events from the compositor, in particular changes of the keymap.
///
/// The events have to be read even if they are of no interest: every keymap comes
/// with an fd, which otherwise stays in flight until the user's limit is reached
/// and sending fds fails with ETOOMANYREFS.
async fn handle_events(
    mut queue: EventQueue<State>,
    conn: Connection,
    state: Arc<Mutex<State>>,
) -> Result<(), DispatchError> {
    let fd = conn
        .as_fd()
        .try_clone_to_owned()
        .map_err(WaylandError::Io)?;
    let fd = AsyncFd::new(fd).map_err(WaylandError::Io)?;
    loop {
        queue.dispatch_pending(&mut lock(&state))?;
        match conn.flush() {
            // sent with the next flush
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
            r => r?,
        }
        let mut ready = fd.readable().await.map_err(WaylandError::Io)?;
        if let Some(guard) = queue.prepare_read() {
            match guard.read() {
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    ready.clear_ready()
                }
                r => {
                    r?;
                }
            }
        }
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().expect("lock")
}

impl WlrootsEmulation {
    pub(crate) fn new() -> Result<Self, WlrootsEmulationCreationError> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();

        let seat: wl_seat::WlSeat = globals
            .bind(&qh, 7..=8, ())
            .map_err(|e| WaylandBindError::new(e, "wl_seat 7..=8"))?;

        let vpm: VpManager = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| WaylandBindError::new(e, "wlr-virtual-pointer-unstable-v1"))?;
        let vkm: VkManager = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| WaylandBindError::new(e, "virtual-keyboard-unstable-v1"))?;

        let input_for_client: HashMap<EmulationHandle, VirtualInput> = HashMap::new();

        let mut state = State {
            keymap: None,
            keyboard: None,
            input_for_client,
            seat,
            vpm,
            vkm,
            qh,
        };
        while state.keymap.is_none() {
            queue.blocking_dispatch(&mut state)?;
        }
        let state = Arc::new(Mutex::new(state));
        let events = handle_events(queue, conn.clone(), state.clone());
        let event_task = tokio::spawn(async move {
            // the connection is unusable, so emulating input fails as well
            if let Err(e) = events.await {
                log::error!("wayland connection failed: {e}");
            }
        });
        Ok(WlrootsEmulation {
            last_flush_failed: false,
            state,
            conn,
            event_task,
        })
    }

    /// waits until the compositor has handled all previous requests
    async fn sync(&self) -> Result<(), WaylandError> {
        let done = Arc::new(Notify::new());
        let qh = lock(&self.state).qh.clone();
        self.conn.display().sync(&qh, done.clone());
        loop {
            match self.conn.flush() {
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    sleep(Duration::from_millis(10)).await
                }
                r => break r?,
            }
        }
        // dispatched by `handle_events`
        done.notified().await;
        Ok(())
    }
}

impl State {
    fn add_client(&mut self, client: EmulationHandle) {
        let pointer: Vp = self.vpm.create_virtual_pointer(None, &self.qh, ());

        let keyboard: Vk = self.vkm.create_virtual_keyboard(&self.seat, &self.qh, ());

        // required by the protocol before any key event, this is the seat's own keymap
        let keymap = self.keymap.as_ref().expect("no keymap");
        keymap.apply(&keyboard);

        let vinput = VirtualInput {
            pointer,
            keyboard,
            modifiers: ModifierState::new(keymap),
        };

        self.input_for_client.insert(client, vinput);
    }

    fn destroy_client(&mut self, handle: EmulationHandle) {
        if let Some(input) = self.input_for_client.remove(&handle) {
            input.pointer.destroy();
            input.keyboard.destroy();
        }
    }

    fn update_keymap(&mut self, keymap: Keymap) {
        if let Some(current) = &self.keymap {
            // also announced when the active keyboard changes, e.g. to a virtual one
            if current.content == keymap.content {
                return;
            }
            log::debug!("keymap changed");
        }
        for input in self.input_for_client.values_mut() {
            input.set_keymap(&keymap);
        }
        self.keymap = Some(keymap);
    }
}

#[async_trait]
impl Emulation for WlrootsEmulation {
    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        let mut state = lock(&self.state);
        if let Some(virtual_input) = state.input_for_client.get_mut(&handle) {
            if self.last_flush_failed {
                match self.conn.flush() {
                    Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                        /*
                         * outgoing buffer is full - sending more events
                         * will overwhelm the output buffer and leave the
                         * wayland connection in a broken state
                         */
                        log::warn!("can't keep up, discarding event: ({handle}) - {event:?}");
                        return Ok(());
                    }
                    _ => {}
                }
            }
            virtual_input
                .consume_event(event)
                .unwrap_or_else(|_| panic!("failed to convert event: {event:?}"));
            match self.conn.flush() {
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.last_flush_failed = true;
                    log::warn!("can't keep up, discarding event: ({handle}) - {event:?}");
                }
                Ok(()) => self.last_flush_failed = false,
                Err(e) => Err(e)?,
            }
        }
        Ok(())
    }

    async fn create(&mut self, handle: EmulationHandle) {
        lock(&self.state).add_client(handle);
        if let Err(e) = self.conn.flush() {
            log::error!("{e}");
        }
    }
    async fn destroy(&mut self, handle: EmulationHandle) {
        lock(&self.state).destroy_client(handle);
        if let Err(e) = self.conn.flush() {
            log::error!("{e}");
        }
    }
    async fn terminate(&mut self) {
        // The compositor may drop requests that it has not read yet when the
        // connection is closed. Buttons would then stay pressed.
        match timeout(SYNC_TIMEOUT, self.sync()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log::warn!("could not release all input: {e}"),
            Err(_) => log::warn!("the compositor does not respond, input may not be released"),
        }
    }
}

struct VirtualInput {
    pointer: Vp,
    keyboard: Vk,
    /// none if the keymap could not be compiled
    modifiers: Option<ModifierState>,
}

impl VirtualInput {
    fn set_keymap(&mut self, keymap: &Keymap) {
        keymap.apply(&self.keyboard);
        let previous = self.modifiers.take();
        self.modifiers = ModifierState::new(keymap);
        if let (Some(modifiers), Some(previous)) = (&mut self.modifiers, &previous) {
            modifiers.restore(previous);
            // a new keymap may reset the modifiers
            let mods = modifiers.modifiers();
            if mods != Modifiers::default() {
                mods.apply(&self.keyboard);
            }
        }
    }

    fn consume_event(&mut self, event: Event) -> Result<(), ()> {
        // the peer's timestamps use its own clock and unit (libei sends microseconds,
        // windows and macos send 0); clients compare them to detect double clicks
        let now: u32 = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u32;

        match event {
            Event::Pointer(e) => {
                match e {
                    PointerEvent::Motion { dx, dy, .. } => self.pointer.motion(now, dx, dy),
                    PointerEvent::Button { button, state, .. } => {
                        let state: ButtonState = state.try_into()?;
                        self.pointer.button(now, button, state);
                    }
                    PointerEvent::Axis { axis, value, .. } => {
                        let axis: Axis = (axis as u32).try_into()?;
                        self.pointer.axis(now, axis, value);
                        self.pointer.axis_source(AxisSource::Continuous);
                        self.pointer.frame();
                    }
                    PointerEvent::AxisDiscrete120 { axis, value } => {
                        let axis: Axis = (axis as u32).try_into()?;
                        self.pointer
                            .axis_discrete(now, axis, value as f64 / 8., value / 120);
                        self.pointer.axis_source(AxisSource::Wheel);
                        self.pointer.frame();
                    }
                }
                self.pointer.frame();
            }
            Event::Keyboard(e) => match e {
                KeyboardEvent::Key { key, state, .. } => {
                    self.keyboard.key(now, key, state as u32);
                    // compositors apply this mask as is, they do not derive it from key events
                    if let Some(modifiers) = &mut self.modifiers {
                        if let Some(mods) = modifiers.update_key(key, state == 1) {
                            mods.apply(&self.keyboard);
                        }
                    }
                }
                KeyboardEvent::Modifiers {
                    depressed,
                    latched,
                    locked,
                    group,
                } => {
                    let mods = Modifiers {
                        depressed,
                        latched,
                        locked,
                        group,
                    };
                    // Synchronize internal modifier state, assuming server is authoritative
                    if let Some(modifiers) = &mut self.modifiers {
                        modifiers.update_modifiers(mods);
                    }
                    mods.apply(&self.keyboard);
                }
            },
        }
        Ok(())
    }
}

delegate_noop!(State: Vp);
delegate_noop!(State: Vk);
delegate_noop!(State: VpManager);
delegate_noop!(State: VkManager);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut State,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
    }
}

impl Dispatch<WlCallback, Arc<Notify>> for State {
    fn event(
        _: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        done: &Arc<Notify>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            done.notify_one();
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: <WlKeyboard as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format, fd, size } = event {
            // the seat temporarily has no keymap, keep the last one
            if state.keymap.is_some() && format != WEnum::Value(KeymapFormat::XkbV1) {
                return;
            }
            match Keymap::new(format.into(), fd, size) {
                Ok(keymap) => state.update_keymap(keymap),
                Err(e) => log::warn!("could not read keymap: {e}"),
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: <WlSeat as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        qhandle: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            // sent again whenever a device is added or removed
            if !capabilities.contains(wl_seat::Capability::Keyboard) {
                if let Some(keyboard) = state.keyboard.take() {
                    keyboard.release();
                }
            } else if state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qhandle, ()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use input_event::scancode::Linux::{
        KeyA, KeyCapsLock, KeyLeftShift, KeyRightAlt, KeyRightMeta,
    };

    const SHIFT: u32 = 1 << 0;
    const LOCK: u32 = 1 << 1;
    const MOD1: u32 = 1 << 3;
    const MOD4: u32 = 1 << 6;
    const MOD5: u32 = 1 << 7;

    fn state(layout: &str, variant: &str, options: &str) -> ModifierState {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            layout,
            variant,
            Some(options.to_owned()),
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("keymap");
        ModifierState::from_text(keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)).expect("state")
    }

    fn depressed(state: &mut ModifierState, key: u32, pressed: bool) -> Option<u32> {
        state.update_key(key, pressed).map(|mods| mods.depressed)
    }

    #[test]
    fn right_alt_depends_on_the_layout() {
        let key = KeyRightAlt as u32;
        assert_eq!(depressed(&mut state("us", "", ""), key, true), Some(MOD1));
        for (layout, variant) in [("de", ""), ("us", "colemak_dh")] {
            let mut state = state(layout, variant, "");
            assert_eq!(depressed(&mut state, key, true), Some(MOD5));
            assert_eq!(depressed(&mut state, key, false), Some(0));
        }
    }

    #[test]
    fn options_are_respected() {
        let key = KeyRightMeta as u32;
        assert_eq!(depressed(&mut state("us", "", ""), key, true), Some(MOD4));
        let mut state = state("us", "", "lv3:rwin_switch");
        assert_eq!(depressed(&mut state, key, true), Some(MOD5));
    }

    #[test]
    fn caps_lock_toggles() {
        let mut state = state("us", "", "");
        for locked in [LOCK, 0] {
            state.update_key(KeyCapsLock as u32, true);
            state.update_key(KeyCapsLock as u32, false);
            let mods = state.modifiers();
            assert_eq!((mods.depressed, mods.locked), (0, locked));
        }
    }

    #[test]
    fn repeated_press_needs_one_release() {
        let mut state = state("us", "", "");
        let key = KeyLeftShift as u32;
        assert_eq!(depressed(&mut state, key, true), Some(SHIFT));
        assert_eq!(depressed(&mut state, key, true), None);
        assert_eq!(depressed(&mut state, key, false), Some(0));
    }

    #[test]
    fn other_keys_do_not_change_modifiers() {
        assert_eq!(state("us", "", "").update_key(KeyA as u32, true), None);
    }

    #[test]
    fn keymap_change_keeps_held_keys_and_locks() {
        let mut previous = state("us", "", "");
        previous.update_key(KeyCapsLock as u32, true);
        previous.update_key(KeyCapsLock as u32, false);
        assert_eq!(
            depressed(&mut previous, KeyRightAlt as u32, true),
            Some(MOD1)
        );

        let mut state = state("de", "", "");
        state.restore(&previous);
        let mods = state.modifiers();
        assert_eq!((mods.depressed, mods.locked), (MOD5, LOCK));

        state.update_key(KeyRightAlt as u32, false);
        let mods = state.modifiers();
        assert_eq!((mods.depressed, mods.locked), (0, LOCK));
    }
}
