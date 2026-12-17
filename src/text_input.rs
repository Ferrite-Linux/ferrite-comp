//! Text fields in apps (text-input-v3): an app says when one of its fields
//! has focus and where the caret is, so the on-screen keyboard can come up
//! and keep the field in view. What's typed arrives as ordinary keys, so we
//! never send text through this protocol.

use smithay::{
    reexports::{
        wayland_protocols::wp::text_input::zv3::server::{
            zwp_text_input_manager_v3::{self, ZwpTextInputManagerV3},
            zwp_text_input_v3::{self, ZwpTextInputV3},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::ClientId, protocol::wl_surface::WlSurface,
        },
    },
    utils::{Logical, Rectangle},
};

use crate::state::Ferrite;

/// What an app said about its field (applied on commit).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Field {
    enabled: bool,
    /// The caret, in the surface's coordinates.
    caret: Option<Rectangle<i32, Logical>>,
}

struct Instance {
    object: ZwpTextInputV3,
    pending: Field,
    current: Field,
    /// The app said (again) that the field is being used.
    asked: bool,
}

#[derive(Default)]
pub struct TextInputs {
    instances: Vec<Instance>,
    focus: Option<WlSurface>,
}

impl TextInputs {
    pub fn new(dh: &DisplayHandle) -> Self {
        dh.create_global::<Ferrite, ZwpTextInputManagerV3, _>(1, ());
        Self::default()
    }

    /// Keyboard focus moved.
    pub fn set_focus(&mut self, surface: Option<WlSurface>) {
        if self.focus == surface {
            return;
        }
        let old = std::mem::replace(&mut self.focus, surface);
        self.instances.retain(|i| i.object.is_alive());
        for i in &mut self.instances {
            if let Some(s) = old.as_ref()
                && s.is_alive()
                && s.client() == i.object.client()
            {
                i.object.leave(s);
            }
            i.pending = Field::default();
            i.current = Field::default();
            if let Some(s) = self.focus.as_ref()
                && s.client() == i.object.client()
            {
                i.object.enter(s);
            }
        }
    }

    /// The focused text field: its window's surface and the caret there.
    pub fn field(&self) -> Option<(&WlSurface, Option<Rectangle<i32, Logical>>)> {
        let focus = self.focus.as_ref()?;
        let client = focus.client()?;
        self.instances
            .iter()
            .filter(|i| i.current.enabled && i.object.client().as_ref() == Some(&client))
            .map(|i| (focus, i.current.caret))
            .next_back()
    }
}

impl GlobalDispatch<ZwpTextInputManagerV3, ()> for Ferrite {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwpTextInputManagerV3>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }
}

impl Dispatch<ZwpTextInputManagerV3, ()> for Ferrite {
    fn request(
        state: &mut Self,
        client: &Client,
        _: &ZwpTextInputManagerV3,
        request: zwp_text_input_manager_v3::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let zwp_text_input_manager_v3::Request::GetTextInput { id, .. } = request {
            let object = init.init(id, ());
            if let Some(s) = state.text_inputs.focus.as_ref()
                && s.client().as_ref() == Some(client)
            {
                object.enter(s);
            }
            state.text_inputs.instances.push(Instance {
                object,
                pending: Field::default(),
                current: Field::default(),
                asked: false,
            });
        }
    }
}

impl Dispatch<ZwpTextInputV3, ()> for Ferrite {
    fn request(
        state: &mut Self,
        _: &Client,
        object: &ZwpTextInputV3,
        request: zwp_text_input_v3::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let Some(i) = state
            .text_inputs
            .instances
            .iter_mut()
            .find(|i| &i.object == object)
        else {
            return;
        };
        match request {
            zwp_text_input_v3::Request::Enable => {
                i.asked = true;
                i.pending = Field {
                    enabled: true,
                    caret: None,
                }
            }
            zwp_text_input_v3::Request::Disable => i.pending = Field::default(),
            zwp_text_input_v3::Request::SetCursorRectangle {
                x,
                y,
                width,
                height,
            } => {
                i.pending.caret = Some(Rectangle::new(
                    (x, y).into(),
                    (width.max(0), height.max(0)).into(),
                ))
            }
            zwp_text_input_v3::Request::Commit => {
                let was = std::mem::replace(&mut i.current, i.pending);
                let opened = std::mem::take(&mut i.asked) && i.current.enabled;
                if was != i.current || opened {
                    state.text_field_changed(opened);
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, object: &ZwpTextInputV3, _: &()) {
        state.text_inputs.instances.retain(|i| &i.object != object);
        state.text_field_changed(false);
    }
}
