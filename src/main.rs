mod agent;
mod animalfilter;
mod app;
mod collector;
mod controller;
mod data;
mod datatable_view;
mod settings_panel;
mod sidebar;
mod statusbar;
mod titlebar;
mod toolbar;

use app::AppView;
use gpui_kit::{component::TitleBar, *};

fn main() {
    // 把 panic 文本强制写到 stderr（会进 assistant.log），
    // 用来区分"进程崩溃"和"被外部直接终止"（后者日志会干净地停住，无 panic）。
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        eprintln!("[panic] {info}");
        default_hook(info);
    }));

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(|cx| {
            gpui_kit::init(cx);

            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(80.), px(80.)),
                    size: size(px(960.), px(640.)),
                })),
                ..TitleBar::window_options()
            };

            let _window = gpui_kit::open_window(options, cx, |window, cx| {
                // 观测窗口关闭来源：换图/拾取时助手多次"自己消失"，又没有崩溃报告，
                // 说明是走了正常的窗口关闭路径（多为关闭按钮被误触）。打一行日志便于定位。
                window.on_window_should_close(cx, |_, _| {
                    eprintln!("[window] 收到关闭请求（WM_CLOSE）");
                    true // 放行关闭，保持原有行为不变
                });
                cx.new(|cx| AppView::new(window, cx))
            })
            .expect("failed to open window");
        });
}
