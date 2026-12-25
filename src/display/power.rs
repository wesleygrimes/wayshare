//! Turns on a monitor that is asleep (DPMS off), through wlr-output-power-management.
//!
//! Hyprland's own `dpms` dispatcher differs between its config languages, and turning one
//! monitor on with it stops input from waking the others. This protocol does neither.

use anyhow::{Context, Result, anyhow, ensure};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols_wlr::output_power_management::v1::client::{
    zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1,
    zwlr_output_power_v1::{self as output_power, Mode, ZwlrOutputPowerV1},
};

/// Turns `output` on if it is asleep. Returns whether it was.
pub fn wake(output: &str) -> Result<bool> {
    let conn = super::connect_wayland().context("connect to Wayland")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let manager: ZwlrOutputPowerManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .context("zwlr_output_power_manager_v1")?;
    let mut state = State::default();
    for global in globals.contents().clone_list() {
        if global.interface == wl_output::WlOutput::interface().name {
            // Version 4 added the name event.
            let version = global.version.min(4);
            globals
                .registry()
                .bind::<wl_output::WlOutput, _, _>(global.name, version, &qh, ());
        }
    }
    queue.roundtrip(&mut state)?;
    let (wl_output, _) = state
        .outputs
        .iter()
        .find(|(_, name)| name == output)
        .ok_or_else(|| anyhow!("output {output} not found"))?;

    // The compositor reports the current mode on creation and again after each change.
    let power = manager.get_output_power(wl_output, &qh, ());
    queue.roundtrip(&mut state)?;
    if state.mode == Some(Mode::On) {
        return Ok(false);
    }
    power.set_mode(Mode::On);
    queue.roundtrip(&mut state)?;
    ensure!(state.mode == Some(Mode::On), "{output} did not turn on");
    Ok(true)
}

#[derive(Default)]
struct State {
    outputs: Vec<(wl_output::WlOutput, String)>,
    /// `None` until reported, or once the compositor gives up on the output.
    mode: Option<Mode>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.outputs.push((output.clone(), name));
        }
    }
}

impl Dispatch<ZwlrOutputPowerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputPowerV1,
        event: output_power::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            output_power::Event::Mode {
                mode: WEnum::Value(mode),
            } => state.mode = Some(mode),
            output_power::Event::Failed => state.mode = None,
            _ => {}
        }
    }
}

delegate_noop!(State: ZwlrOutputPowerManagerV1);
