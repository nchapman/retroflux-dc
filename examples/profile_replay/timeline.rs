//! Turn the spans of one step into nanoseconds per frame that Lab can plot,
//! and estimate what the step would gain if one part of it were faster.
use native_retroflux_dc::timeline::{Event, Span};
use std::{cell::RefCell, collections::BTreeMap};

type Series = BTreeMap<String, Vec<u64>>;

thread_local! {
    static SERIES: RefCell<Series> = RefCell::default();
}

/// The series of all steps recorded.
pub(super) fn finish() -> Series {
    SERIES.take()
}

/// Time in each event less that in the events nested in it.
fn own_times(events: &[Event]) -> Vec<(Event, u64)> {
    let mut out: Vec<_> = events.iter().map(|&e| (e, e.end - e.start)).collect();
    // Parents first: they start no later and end no earlier.
    out.sort_by_key(|(e, _)| (e.start, u64::MAX - e.end));
    for i in 0..out.len() {
        let child = out[i].0;
        let parent = out[..i]
            .iter()
            .rposition(|(p, _)| p.thread == child.thread && p.end >= child.end);
        if let Some(parent) = parent {
            out[parent].1 = out[parent].1.saturating_sub(child.end - child.start);
        }
    }
    out
}

/// How long the step would take with the host thread's own work `scale` times
/// as long. It gets to each render sooner, and may have to wait for more of it.
fn with_host_work(step: u64, scale: f64, events: &[(Event, u64)]) -> f64 {
    let waits: u64 = own(events, "wait.");
    let waits_between = |start: u64, end: u64| -> u64 {
        let within = events.iter().filter(|(e, _)| {
            e.span.name().starts_with("wait.") && e.start >= start && e.end <= end
        });
        within.map(|(_, ns)| ns).sum()
    };
    let mut total = step.saturating_sub(waits) as f64 * scale + waits as f64;
    let mut renders = events.iter().filter(|(e, _)| e.span == Span::Render);
    let mut posted = events.iter().filter(|(e, _)| e.span == Span::HostLatch);
    for (need, _) in events.iter().filter(|(e, _)| e.span == Span::WaitRender) {
        let (Some((render, _)), Some((post, _))) = (renders.next(), posted.next()) else {
            break;
        };
        let gap = need.start.saturating_sub(post.end);
        let idle = waits_between(post.end, need.start).min(gap);
        let busy = (gap - idle) as f64 * scale + idle as f64;
        let waited = (need.end - need.start) as f64;
        total += (render.end.saturating_sub(post.end) as f64 - busy).max(0.) - waited;
    }
    total
}

fn own(events: &[(Event, u64)], prefix: &str) -> u64 {
    let matching = events
        .iter()
        .filter(|(e, _)| e.span.name().starts_with(prefix));
    matching.map(|(_, ns)| ns).sum()
}

/// The renderer's own spans don't know who called it. On the host thread they
/// are part of drawing to a texture, and the GPU's share is a wait.
fn attribute(events: &[Event]) -> Vec<Event> {
    let host = events.iter().find(|e| e.span == Span::HostField);
    let host = host.map(|e| e.thread);
    let mut events = events.to_vec();
    for event in events.iter_mut().filter(|e| Some(e.thread) == host) {
        event.span = match event.span {
            Span::RenderPrepare | Span::RenderCopy => Span::HostDraw,
            Span::RenderGpu => Span::WaitDraw,
            span => span,
        };
    }
    events
}

pub(super) fn record(step: u64, events: &[Event]) {
    let events = own_times(&attribute(events));
    let add = |name: String, ns: u64| {
        SERIES.with_borrow_mut(|series| series.entry(name).or_default().push(ns));
    };
    for &span in Span::ALL {
        add(format!("time.{}", span.name()), own(&events, span.name()));
    }
    let field = events.iter().filter(|(e, _)| e.span == Span::HostField);
    let field: u64 = field.map(|(e, _)| e.end - e.start).sum();
    add("time.host.frontend".into(), step.saturating_sub(field));
    // What the step would gain from faster work on the host thread, less what
    // it would then have to wait for renders.
    let halved = with_host_work(step, 0.5, &events);
    add(
        "gain.host_twice_as_fast".into(),
        (step as f64 - halved).max(0.) as u64,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::{self, ThreadId};

    fn event(span: Span, thread: ThreadId, start: u64, end: u64) -> Event {
        Event {
            span,
            thread,
            start,
            end,
        }
    }

    fn threads() -> [ThreadId; 2] {
        let worker = thread::spawn(|| thread::current().id()).join().unwrap();
        [thread::current().id(), worker]
    }

    #[test]
    fn time_in_a_nested_span_counts_once_and_only_on_its_own_thread() {
        let [host, worker] = threads();
        let events = own_times(&[
            event(Span::WaitDisc, host, 30, 40),
            event(Span::HostSound, host, 20, 50),
            event(Span::Sound, worker, 10, 90),
            event(Span::HostField, host, 0, 100),
        ]);
        assert_eq!(own(&events, "wait.disc"), 10);
        assert_eq!(own(&events, "host.sound"), 20);
        assert_eq!(own(&events, "host.sh4_and_devices"), 70);
        assert_eq!(own(&events, "sound.run"), 80);
    }

    /// A render from 10 to `done` that the host thread needs at 50.
    fn step_with_render_until(done: u64) -> Vec<(Event, u64)> {
        let [host, worker] = threads();
        own_times(&[
            event(Span::HostLatch, host, 0, 10),
            event(Span::Render, worker, 10, done),
            event(Span::WaitRender, host, 50, done.max(50)),
            event(Span::HostField, host, 0, 100),
        ])
    }

    #[test]
    fn faster_host_work_gains_in_full_when_the_render_is_done_by_then() {
        assert_eq!(with_host_work(100, 0.5, &step_with_render_until(20)), 50.);
    }

    #[test]
    fn faster_host_work_only_waits_longer_when_the_render_is_late() {
        // 30 of its 80 were waiting. Half of the 40 before that joins them.
        assert_eq!(with_host_work(100, 1., &step_with_render_until(80)), 100.);
        assert_eq!(with_host_work(100, 0.5, &step_with_render_until(80)), 85.);
    }

    #[test]
    fn faster_host_work_does_not_shorten_other_waits_before_a_render() {
        let [host, worker] = threads();
        let events = own_times(&[
            event(Span::HostLatch, host, 0, 10),
            event(Span::Render, worker, 10, 50),
            event(Span::WaitDisc, host, 10, 40),
            event(Span::WaitRender, host, 50, 50),
            event(Span::HostField, host, 0, 100),
        ]);
        // 70 of work halves. The render, due 35 after its latch instead of
        // 40, is then 5 late.
        assert_eq!(with_host_work(100, 0.5, &events), 70.);
    }

    #[test]
    fn a_picture_drawn_on_the_host_thread_is_not_the_render_threads_work() {
        let [host, worker] = threads();
        let events = own_times(&attribute(&[
            event(Span::RenderPrepare, host, 10, 20),
            event(Span::RenderGpu, host, 20, 50),
            event(Span::RenderCopy, host, 50, 55),
            event(Span::HostDraw, host, 10, 60),
            event(Span::RenderGpu, worker, 0, 7),
            event(Span::HostField, host, 0, 100),
        ]));
        assert_eq!(own(&events, "host.draw_to_texture"), 20);
        assert_eq!(own(&events, "wait.draw"), 30);
        assert_eq!(own(&events, "render."), 7);
    }

    #[test]
    fn a_step_without_a_render_scales() {
        assert_eq!(with_host_work(100, 0.5, &[]), 50.);
    }
}
