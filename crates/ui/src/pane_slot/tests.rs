use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gpui::{
    AppContext, Context, Entity, IntoElement, ParentElement, Render, Styled, TestAppContext,
    Window, div, px,
};

use super::PaneSlot;

struct CountingPane {
    label: &'static str,
    counter: usize,
    render_count: Arc<AtomicUsize>,
}

impl CountingPane {
    fn new(label: &'static str, render_count: Arc<AtomicUsize>) -> Self {
        Self {
            label,
            counter: 0,
            render_count,
        }
    }

    fn bump(&mut self, cx: &mut Context<Self>) {
        self.counter += 1;

        cx.notify();
    }
}

impl Render for CountingPane {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.fetch_add(1, Ordering::SeqCst);

        div()
            .size_full()
            .child(format!("{}: {}", self.label, self.counter))
    }
}

struct ParallelHost {
    sidebar: Entity<CountingPane>,
    content: Entity<CountingPane>,
}

impl Render for ParallelHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .size_full()
            .child(PaneSlot::width(self.sidebar.clone(), px(220.0)))
            .child(PaneSlot::fill(self.content.clone()))
    }
}

#[gpui::test]
fn notifying_one_pane_slot_does_not_rerender_sibling_slot(cx: &mut TestAppContext) {
    let sidebar_renders = Arc::new(AtomicUsize::new(0));
    let content_renders = Arc::new(AtomicUsize::new(0));

    let (host, visual_cx) = cx.add_window_view(|_window, cx| {
        let sidebar = cx.new(|_| CountingPane::new("sidebar", Arc::clone(&sidebar_renders)));
        let content = cx.new(|_| CountingPane::new("content", Arc::clone(&content_renders)));

        ParallelHost { sidebar, content }
    });

    visual_cx.run_until_parked();

    let initial_sidebar = sidebar_renders.load(Ordering::SeqCst);
    let initial_content = content_renders.load(Ordering::SeqCst);

    assert!(initial_sidebar >= 1);
    assert!(initial_content >= 1);

    let content_entity = host.read_with(visual_cx, |view, _| view.content.clone());

    content_entity.update(visual_cx, |pane, cx| pane.bump(cx));
    visual_cx.run_until_parked();

    assert_eq!(sidebar_renders.load(Ordering::SeqCst), initial_sidebar);
    assert_eq!(content_renders.load(Ordering::SeqCst), initial_content + 1);
}
