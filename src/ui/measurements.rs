//! Only timestamps and coarse screen categories leave this module. The
//! endpoint is Winit's next redraw request, not the monitor's presentation.
use super::{Kind, slint_main::Overview};
use litetoken::diagnostics::{self, UiActivity};
use slint::{
    ComponentHandle,
    winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent},
};
use std::{cell::Cell, time::Instant};

#[derive(Default, Clone, Copy)]
struct View {
    opening: Option<Instant>,
    tray_opened: Option<Instant>,
    usage_ready: Option<Instant>,
    manual: Option<(Instant, Instant)>,
    query: Option<(u64, Instant)>,
    result: Option<(u64, Instant)>,
}

thread_local! {
    static MAIN: Cell<View> = Cell::new(View::default());
    static TRAY: Cell<View> = Cell::new(View::default());
}

fn slot(kind: Kind) -> &'static std::thread::LocalKey<Cell<View>> {
    match kind {
        Kind::Main => &MAIN,
        Kind::Quick => &TRAY,
    }
}

pub(super) fn opening(kind: Kind) {
    if diagnostics::active() {
        let now = Instant::now();
        slot(kind).set(View {
            opening: Some(now),
            tray_opened: (kind == Kind::Quick).then_some(now),
            ..Default::default()
        });
    }
}

pub(super) fn tray_usage_ready(run: crate::app::SyncRun) {
    let mut view = TRAY.get();
    if view.tray_opened.is_some_and(|start| run.started >= start) {
        if run.full {
            view.tray_opened = None;
        } else {
            view.usage_ready = Some(Instant::now());
        }
        TRAY.set(view);
    }
}

pub(super) fn manual_ready(kind: Kind, started: Instant) {
    let mut view = slot(kind).get();
    view.manual = Some((started, Instant::now()));
    slot(kind).set(view);
}

pub(super) fn close(kind: Kind) {
    slot(kind).set(View::default());
    diagnostics::window(kind, false);
}

pub(super) fn query(kind: Kind, id: u64) {
    if !diagnostics::active() {
        return;
    }
    let mut view = slot(kind).get();
    view.query = Some((id, Instant::now()));
    view.result = None;
    slot(kind).set(view);
}

pub(super) fn ready(kind: Kind, id: u64) {
    if !diagnostics::active() {
        return;
    }
    let mut view = slot(kind).get();
    if view.query.is_some_and(|(current, _)| current == id) {
        view.result = view.query.take();
        slot(kind).set(view);
    }
}

pub(super) fn redraw(kind: Kind) {
    if !diagnostics::active() {
        return;
    }
    let mut view = slot(kind).get();
    if let Some(start) = view.opening.take() {
        diagnostics::ui(
            match kind {
                Kind::Main => UiActivity::MainOpen,
                Kind::Quick => UiActivity::TrayOpen,
            },
            start,
            None,
        );
    }
    if let Some((id, start)) = view.result.take() {
        diagnostics::ui(
            match kind {
                Kind::Main => UiActivity::MainResults,
                Kind::Quick => UiActivity::TrayResults,
            },
            start,
            Some(id),
        );
        // Count only the first redraw for a query issued after the new
        // usage was committed, never the initial cached value.
        if view.usage_ready.is_some_and(|at| start >= at)
            && let Some(opened) = view.tray_opened.take()
        {
            diagnostics::ui(UiActivity::TrayFresh, opened, Some(id));
        }
        if let Some((started, ready)) = view.manual
            && start >= ready
        {
            view.manual = None;
            let activity = match kind {
                Kind::Main => UiActivity::ManualMain,
                Kind::Quick => UiActivity::ManualTray,
            };
            diagnostics::ui(activity, started, Some(id));
        }
    }
    slot(kind).set(view);
}

fn screen(app: &Overview) -> UiActivity {
    if app.get_editor_open() {
        UiActivity::Settings
    } else if app.get_usage_details().open {
        UiActivity::Details
    } else if app.get_comparison_open() {
        UiActivity::Comparison
    } else if app.get_composition_open() {
        UiActivity::Composition
    } else if app.get_data().analysis.open {
        UiActivity::Analysis
    } else {
        UiActivity::Overview
    }
}

pub(super) fn hook(app: &Overview) {
    let weak = app.as_weak();
    let mut input = None;
    let mut last = screen(app);
    app.window().on_winit_window_event(move |_, event| {
        if diagnostics::active() {
            match event {
                WindowEvent::MouseInput { .. } | WindowEvent::KeyboardInput { .. } => {
                    input = Some(Instant::now());
                }
                WindowEvent::RedrawRequested => {
                    redraw(Kind::Main);
                    if let Some(start) = input.take()
                        && let Some(app) = weak.upgrade()
                    {
                        let current = screen(&app);
                        if current != last {
                            diagnostics::ui(current, start, None);
                            last = current;
                        }
                    }
                }
                _ => {}
            }
        }
        EventResult::Propagate
    });
}
