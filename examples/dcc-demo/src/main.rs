#![cfg(target_os = "macos")]

mod scene;

use nsh_core::prelude::*;
use nsh_render_wgpu::{WgpuDeviceDomain, WgpuOptions};
use scene::DccScene;
use serde_json::json;

#[component]
fn App() -> impl IntoElement {
    let turntable = signal(true);
    let normals = signal(false);
    let viewport = element_ref();
    let camera = signal("Orbit: drag · Zoom: wheel".to_owned());
    let selection = signal("Nothing selected".to_owned());
    let frames = signal("GPU starting…".to_owned());

    view()
        .flex_1()
        .flex_col()
        .bg(rgb(0x11151d))
        .child(
            view()
                .h(px(58.0))
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(20.0))
                .border_b_1()
                .border_color(rgb(0x273142))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(
                            text("NSH")
                                .text_size(px(20.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0xf39a54)),
                        )
                        .child(
                            text("DCC VIEWPORT")
                                .text_size(px(12.0))
                                .text_color(rgb(0x94a3b8)),
                        ),
                )
                .child(
                    text("wgpu · Metal · AppKit")
                        .text_size(px(12.0))
                        .text_color(rgb(0x64748b)),
                ),
        )
        .child(
            view()
                .flex_1()
                .flex_row()
                .child(
                    view()
                        .flex_1()
                        .flex_col()
                        .child(
                            native("dcc.viewport")
                                .element_ref(&viewport)
                                .prop("turntable", move || json!(turntable.get()))
                                .prop("paused", move || json!(!turntable.get()))
                                .prop("shading", move || {
                                    json!(if normals.get() { "normals" } else { "material" })
                                })
                                .on_native_event(move |event: &NativeEvent| match &*event.name {
                                    "cameraChange" => {
                                        let yaw = event.data["yaw"].as_f64().unwrap_or_default();
                                        let pitch =
                                            event.data["pitch"].as_f64().unwrap_or_default();
                                        let distance =
                                            event.data["distance"].as_f64().unwrap_or_default();
                                        camera.set(format!(
                                    "Camera · yaw {yaw:.2} · pitch {pitch:.2} · d {distance:.1}"
                                ));
                                    }
                                    "selectionChange" => {
                                        selection.set(format!("Selected · {}", event.data["ids"]));
                                    }
                                    "deviceReady" => {
                                        log::info!(
                                            "viewport attached to shared device domain {}",
                                            event.data["domainId"]
                                        );
                                    }
                                    "frameStats" => {
                                        let submitted =
                                            event.data["submitted"].as_u64().unwrap_or_default();
                                        let displayed =
                                            event.data["displayed"].as_u64().unwrap_or_default();
                                        frames.set(format!(
                                            "GPU · {displayed} presented / {submitted} submitted"
                                        ));
                                    }
                                    "error" => frames
                                        .set(format!("Render error · {}", event.data["message"])),
                                    _ => {}
                                })
                                .flex_1(),
                        )
                        .child(
                            native("dcc.viewport")
                                .prop("turntable", json!(false))
                                .prop("paused", json!(true))
                                .prop("shading", json!("normals"))
                                .on_native_event(|event: &NativeEvent| {
                                    if &*event.name == "deviceReady" {
                                        log::info!(
                                            "second viewport attached to shared device domain {}",
                                            event.data["domainId"]
                                        );
                                    }
                                })
                                .flex_1(),
                        ),
                )
                .child(
                    view()
                        .w(px(276.0))
                        .p(px(18.0))
                        .gap(px(18.0))
                        .border_l_1()
                        .border_color(rgb(0x273142))
                        .bg(rgb(0x171d28))
                        .child(
                            text("SCENE")
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0x64748b)),
                        )
                        .child(
                            view()
                                .gap(px(6.0))
                                .child(
                                    text("Cube")
                                        .text_size(px(16.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xe2e8f0)),
                                )
                                .child(
                                    text("Mesh · PBR material")
                                        .text_size(px(12.0))
                                        .text_color(rgb(0x7d8ba1)),
                                )
                                .child(
                                    text(move || selection.get())
                                        .text_size(px(12.0))
                                        .text_color(rgb(0xf39a54)),
                                ),
                        )
                        .child(
                            view()
                                .gap(px(8.0))
                                .child(
                                    text("DISPLAY")
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(0x64748b)),
                                )
                                .child(action_button("Reset camera", move || {
                                    viewport.command("resetCamera", json!({}))
                                }))
                                .child(action_button(
                                    move || {
                                        if turntable.get() {
                                            "Pause turntable"
                                        } else {
                                            "Resume turntable"
                                        }
                                    },
                                    move || turntable.update(|value| *value = !*value),
                                ))
                                .child(action_button(
                                    move || {
                                        if normals.get() {
                                            "Material colors"
                                        } else {
                                            "Normal colors"
                                        }
                                    },
                                    move || normals.update(|value| *value = !*value),
                                )),
                        )
                        .child(
                            view()
                                .gap(px(6.0))
                                .child(
                                    text("STATUS")
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(0x64748b)),
                                )
                                .child(
                                    text(move || camera.get())
                                        .text_size(px(11.0))
                                        .text_color(rgb(0x94a3b8)),
                                )
                                .child(
                                    text(move || frames.get())
                                        .text_size(px(11.0))
                                        .text_color(rgb(0x94a3b8)),
                                ),
                        ),
                ),
        )
        .child(
            view()
                .h(px(30.0))
                .flex_row()
                .items_center()
                .px(px(14.0))
                .border_t_1()
                .border_color(rgb(0x273142))
                .child(
                    text("Scene 1  ·  Object 1  ·  RGBA8 readback presenter")
                        .text_size(px(11.0))
                        .text_color(rgb(0x64748b)),
                ),
        )
}

fn action_button(
    label: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    view().on_press(on_press).child(
        view()
            .h(px(36.0))
            .justify_center()
            .items_center()
            .rounded(px(6.0))
            .border_1()
            .border_color(rgb(0x344256))
            .bg(rgb(0x202939))
            .child(text(label).text_size(px(12.0)).text_color(rgb(0xd8e1ee))),
    )
}

fn main() -> std::process::ExitCode {
    env_logger::init();
    let components = nsh_render_macos::Components::default();
    let device_domain = WgpuDeviceDomain::new(WgpuOptions::default());
    nsh_render_macos::register_wgpu(
        &components,
        "dcc.viewport",
        device_domain,
        DccScene::default,
    );
    nsh_platform_macos::run_app(
        nsh_platform_macos::AppSource::Rust(
            nsh_platform_macos::Root::of::<App>().app_id("dev.nsh.render.dccdemo"),
        ),
        nsh_platform_macos::AppOptions {
            app_id: "dev.nsh.render.dccdemo".to_owned(),
            title: "NSH Render — DCC Demo".to_owned(),
            size: (1280, 800),
            components,
            ..Default::default()
        },
    )
}
