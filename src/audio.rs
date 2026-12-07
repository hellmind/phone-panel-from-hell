//! Is the default audio output muted? Via libpulse (PipeWire's pulse server): subscribes to sink/server changes and
//! re-reads the default sink only when something changes. Runs on its own thread.
use crate::App;
use libpulse_binding as pa;
use pa::callbacks::ListResult;
use pa::context::subscribe::InterestMaskSet;
use pa::context::{Context, FlagSet, State};
use pa::mainloop::standard::{IterateResult, Mainloop};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

fn listen(app: &App) -> Result<(), String> {
    let mut ml = Mainloop::new().ok_or("no mainloop".to_string())?;
    let mut ctx = Context::new(&ml, "hellpanel").ok_or("no context".to_string())?;
    ctx.connect(None, FlagSet::NOFAIL, None).map_err(|e| e.to_string().unwrap_or_default())?;
    loop {
        if let IterateResult::Quit(_) | IterateResult::Err(_) = ml.iterate(true) {
            return Err("mainloop".into());
        }
        match ctx.get_state() {
            State::Ready => break,
            State::Failed | State::Terminated => return Err("cannot connect to the audio server".into()),
            _ => {}
        }
    }
    let changed = Rc::new(Cell::new(true));
    let c = changed.clone();
    ctx.set_subscribe_callback(Some(Box::new(move |_, _, _| c.set(true))));
    ctx.subscribe(InterestMaskSet::SINK | InterestMaskSet::SERVER, |_| {});
    let muted: Rc<Cell<Option<bool>>> = Rc::new(Cell::new(None));
    let mut last = None;
    loop {
        if changed.replace(false) {
            let m = muted.clone();
            ctx.introspect().get_sink_info_by_name("@DEFAULT_SINK@", move |r| {
                if let ListResult::Item(i) = r {
                    m.set(Some(i.mute));
                }
            });
        }
        if let IterateResult::Quit(_) | IterateResult::Err(_) = ml.iterate(true) {
            return Err("lost the audio server".into());
        }
        if !matches!(ctx.get_state(), State::Ready) {
            return Err("lost the audio server".into());
        }
        if let Some(m) = muted.get() {
            if last != Some(m) {
                last = Some(m);
                app.hub.set("audio", format!(r#"{{"muted":{m}}}"#));
            }
        }
    }
}

pub fn start(app: Arc<App>) {
    std::thread::Builder::new().name("audio".into()).spawn(move || loop {
        if let Err(e) = listen(&app) {
            eprintln!("audio: {e}");
        }
        std::thread::sleep(Duration::from_secs(10));
    }).ok();
}
