use smithay::backend::input::{Event, InputEvent, KeyboardKeyEvent};
use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::virtual_keyboard::{
    VirtualKeyboardBackend, VirtualKeyboardDevice, VirtualKeyboardHandler,
    VirtualKeyboardSpecialEvent,
};

use crate::state::State;

impl VirtualKeyboardHandler for State {
    fn process_virtual_keyboard_event(&mut self, event: InputEvent<VirtualKeyboardBackend>) {
        let keyboard = self.fht.keyboard.clone();
        match event {
            // Virtual keys go straight to the focused client, without triggering keybinds. This
            // also avoids looping with input methods that grab the keyboard.
            InputEvent::Keyboard { event } => {
                self.apply_virtual_keymap(&event.device());
                keyboard.input_forward_bypassing_grab(
                    self,
                    event.key_code(),
                    event.state(),
                    SERIAL_COUNTER.next_serial(),
                    event.time(),
                    true,
                );
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers {
                device,
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            }) => {
                self.apply_virtual_keymap(&device);
                keyboard.with_xkb_state(self, |mut xkb| {
                    xkb.set_modifier_mask(mods_depressed, mods_latched, mods_locked, group)
                });
            }
            InputEvent::DeviceRemoved { .. } => self.restore_keymap(),
            _ => {}
        }
    }
}

impl State {
    /// Virtual keycodes only make sense with the keymap of their `device`.
    fn apply_virtual_keymap(&mut self, device: &VirtualKeyboardDevice) {
        let keyboard = self.fht.keyboard.clone();
        let Some(keymap) = device.keymap() else {
            return;
        };
        if keymap.id() == keyboard.keymap_file().id() {
            return;
        }

        let mods = keyboard.modifier_state().serialized;
        if let Err(err) = keyboard.set_keymap_from_keymap_file(self, keymap) {
            warn!(?err, "Failed to apply virtual keyboard keymap");
            return;
        }
        self.fht.mods_before_virtual_keymap.get_or_insert(mods);
    }

    /// Restore the configured keymap, if a virtual keyboard replaced it.
    pub fn restore_keymap(&mut self) {
        let Some(mods) = self.fht.mods_before_virtual_keymap.take() else {
            return;
        };

        let keyboard = self.fht.keyboard.clone();
        let xkb_config = self.fht.config.input.keyboard.clone();
        if let Err(err) = keyboard.set_xkb_config(self, xkb_config.xkb_config()) {
            error!(?err, "Failed to restore keymap");
            return;
        }

        // Changing the keymap only keeps held keys, not Caps Lock or the active layout.
        let depressed = keyboard.modifier_state().serialized.depressed;
        keyboard.with_xkb_state(self, |mut xkb| {
            xkb.set_modifier_mask(depressed, mods.latched, mods.locked, mods.layout_effective)
        });
    }
}
