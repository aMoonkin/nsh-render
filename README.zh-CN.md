[English](README.md) | [简体中文](README.zh-CN.md)

# nsh-render

给 [Native Shell](vendor/nsh) 应用用的渲染视口。你可以用与后端无关的 `Scene` 词汇描述一帧、
让框架来画，也可以接上自己已有的渲染器，把它的帧交给 NSH。两种情况下，原生视图、渲染 worker、
帧目标、输入和呈现都由 NSH 负责。

这些 crate 还是 0.1.0、没有发布，应用只能按路径依赖本仓库；Rust API 和组件的 wire 协议都会随时
变化。macOS 是开发和验证的平台，Windows 每次 verify 交叉编译、并在另一台机器上人工验证，web
呈现仍是 MVP。详见[限制](#限制)。

## 两种接入方式

| 你手上 | 实现 | 注册 |
| --- | --- | --- |
| 没有渲染器 | `Scene` | `register_component` |
| 自带渲染器 | `FrameSource` | `register_source` |

注册就是在应用的 `#[native_components(...)]` 函数里调用一次。两个契约互不相交：`FrameSource`
看不到场景、draw id 或任何后端类型，场景词汇也不会提到设备或平台。

### 描述场景

`Scene` 回答两个问题：什么变了，下一帧画什么。更新按顺序以属性、命令、动画和输入的形式到达；
一帧由清屏色、一个相机、一盏方向光、带 flat 或 lambert 材质的三角网格和线段组成。

拾取属于这套词汇：`Frame::draw` 返回 `DrawId`，`Frame::pick(request_id, position)` 为该帧记录
一次拾取，答案在 `Scene::picked` 里返回。

```rust
use nsh_render::prelude::*;
use nsh_render::scene::Frame; // the draw list, not the presenter's frame

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

struct MyScene {
    cube: Mesh,
    grid: Lines,
    camera: [[f32; 4]; 4],
}

impl Scene for MyScene {
    fn update(&mut self, update: SceneUpdate) -> Result<(), RenderError> {
        // Props, commands, animation and input.
        Ok(())
    }

    fn frame(&mut self, view: &View, frame: &mut Frame) -> Result<(), RenderError> {
        frame.clear([0.05, 0.05, 0.07, 1.0]);
        frame.set_camera(self.camera);
        frame.set_light([0.4, 0.8, 0.3], [1.0, 1.0, 1.0, 1.0], 0.2);
        frame.draw(
            &self.cube,
            &Material {
                base_color: [0.9, 0.45, 0.2, 1.0],
                shading: Shading::Lambert,
            },
            IDENTITY,
        );
        frame.draw_lines(&self.grid, [0.3, 0.3, 0.35, 1.0], IDENTITY);
        Ok(())
    }
}

// Business events a scene raises, such as a selection change.
impl SceneEvents for MyScene {}
```

```rust
let mut options = RenderOptions::default();
options.sample_count = 4; // a request; the backend may grant less

nsh_render::register_component(components, "app.viewport", options, MyScene::new);
```

TSX 侧用 `nativeComponent("app.viewport", { props, events })` 声明视口。
`examples/dcc-demo` 完整地走了这条路。

### 自带渲染器

`FrameSource` 为每个视图产出 `Frame`：任何平台都可以是 CPU 像素，Apple 平台上是 IOSurface，
Windows 上是共享的 D3D12 纹理。宿主拥有视图和 presenter，源拥有设备、资源和（除非它选择被驱动）
自己的循环。

```rust
use std::sync::Arc;

use nsh_render::{
    AttachedView, FrameClock, FrameSource, PhysicalSize, SourceCapabilities, SourceView,
    ViewBinding,
};

struct MyEngine; // a Vulkan, Metal or custom renderer

impl FrameSource for MyEngine {
    fn capabilities(&self) -> SourceCapabilities {
        // CPU frames everywhere; IOSURFACE or SHARED_TEXTURE where the platform
        // can present them.
        SourceCapabilities::default()
    }

    fn clock(&self) -> FrameClock {
        FrameClock::Pushing
    }

    fn id(&self) -> u64 {
        1
    }

    fn attach(&self, binding: ViewBinding) -> AttachedView {
        // The engine's loop for this view:
        //   1. wait until the view is visible and non-empty,
        //   2. take a lease with `binding.outlet.acquire()` (none: skip),
        //   3. render into an image it owns,
        //   4. call `binding.outlet.deliver(lease, frame)`.
        AttachedView {
            view: Arc::new(MyView),
            updates: None,
        }
    }
}

struct MyView;

impl SourceView for MyView {
    fn set_visible(&self, visible: bool) {}
    fn set_continuous(&self, continuous: bool) {}
    fn set_frame_rate(&self, rate: Option<u32>) {}
    fn set_scale_factor(&self, scale: f32) {}
    fn resize(&self, size: PhysicalSize) {}
    fn shutdown(&self) {}
}
```

```rust
nsh_render::register_source(components, "app.viewport", MyEngine);
```

`FrameClock::Driven` 表示宿主调用 `tick(now, interval)` 时源才绘制，内置的 wgpu 后端就是这样；
`Pushing` 表示源有自己的循环：出帧前先取 lease，帧就绪后 deliver，因此最多领先 presenter 一个
池子的槽位数。两种模式下，隐藏或零尺寸的视图都不会收到工作。

裸的 frame source 收不到业务更新和输入（`updates: None`），也不做拾取，那些属于场景层。

## 目前可用的部分

- wgpu 后端（Metal、D3D12、WebGPU）和测试用的软件光栅器，两者绘制同一套场景词汇。
- macOS：Metal 渲染进保留的 IOSurface，直接作为图层的 contents。CPU 回读是回退路径。
- Windows：D3D12 共享纹理经 DirectComposition visual 合成。CPU 回读是回退路径。
- Web：离屏 WebGPU 帧回读成 PNG data URL。
- macOS 上每视图一个 display link，带可见性调度与帧率上限；Windows 上是 paint gate 时钟。
- 指针、修饰键和键盘输入（没有文本输入），macOS 上还有触控板 pinch。
- 运行时拾取、`frameStats` 统计、设备丢失恢复和 PNG 捕获。

## 限制

- 没有 Linux presenter。`FrameKinds::DMA_BUF` 已经声明，但没有 `Frame` 携带它，也没有任何东西
  呈现它。
- 没有移动端目标。
- frame-source 接缝只有一个真实实现，即 wgpu 后端；其余实现都是测试夹具，还没有接入过 Vulkan、
  Metal 或自研引擎。
- 场景词汇刻意保持很小：没有 MSAA（4x 的请求会被授予 1x，并报告为降级）、纹理、混合、多 pass
  或自定义着色器。逃生门是用 `register_wgpu` 配 `WgpuScene`。
- 没有 CI，也没有公布性能数据。检查靠 `scripts/verify.sh`。
- Windows 靠人工验证，机器不总在。可见性是 domain 级的 paint gate，所以被遮挡的视口在仍在绘制的
  domain 里照样渲染；组合视口在设备丢失后不会重建自己的设备。
- web presenter 给每个视口一个自己的 WebGPU 设备，并且每帧都以 PNG 传输。

## 运行示例

工作区使用 `vendor/nsh` 子模块和它固定的 Rust 1.98.1 工具链。`nsh` 在 `PATH` 上时：

```sh
nsh run examples/dcc-demo
```

或者用 vendored CLI：

```sh
cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

Windows 上也是同一条命令。拖拽或 Alt+拖拽旋转，中键拖拽平移，滚轮或触控板 pinch 缩放，点击
立方体选中它。面板可以重置相机、暂停转台，以及在 Lambert 和 flat 着色之间切换。

### Web

```sh
AR_wasm32_unknown_unknown="$HOME/.rustup/toolchains/1.98.1-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/bin/llvm-ar" \
CC_wasm32_unknown_unknown=clang \
  nsh run --target web examples/dcc-demo
```

这需要 `wasm32-unknown-unknown` 目标、提供上面 `llvm-ar` 的 `llvm-tools` rustup 组件，以及
与 vendored CLI 匹配的 `wasm-bindgen-cli`（目前是 `0.2.129`）。

WebGPU 需要安全上下文：回环地址算，局域网地址不算。所以从另一台机器访问时，先隧道到服务器的回环
端口：

```sh
ssh -N -L 18791:127.0.0.1:8791 user@host
```

然后打开 `http://127.0.0.1:18791/`。

## 验证

```sh
scripts/verify.sh          # the full local matrix
scripts/verify.sh --quick  # fmt, clippy, tests and docs only
```

`verify.sh` 会跑格式化、clippy（`-D warnings`）、workspace 测试、文档构建、demo host 检查、
facade 的 feature 矩阵、Windows 与 wasm 交叉检查，以及依赖方向检查。每一步的日志都在
`target/verify/` 下。

渲染相关的测试不需要窗口：

```sh
cargo test -p nsh-render-cpu --test golden           # the software backend against a committed image
cargo test -p nsh-render-wgpu --test neutral_parity  # wgpu and the software backend draw the same scene
cargo test -p nsh-render-wgpu --test pick_parity     # both backends pick the same draw
```

有意改动渲染结果之后，用
`NSH_RENDER_CPU_UPDATE_GOLDEN=1 cargo test -p nsh-render-cpu --test golden` 重新生成基准图。

两个脚本跑真实路径，都需要解锁的 GUI 会话：

```sh
scripts/smoke-macos.sh   # the demo in a temporary .app, captured to target/verify/smoke-macos.png
scripts/smoke-web.sh     # headless Chrome over CDP, captured to target/verify/smoke-web.png
```

`smoke-macos.sh` 在锁屏时以状态码 2 退出。

要自己抓取真实的 Metal 管线和 AppKit 合成结果：

```sh
NSH_RENDER_CAPTURE="$PWD/target/dcc-demo.png" \
  cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

捕获在第 8 个提交的帧之后写出，`NSH_RENDER_CAPTURE_AFTER=<serial>` 可以推迟它。四个诊断开关
分别演练恢复、可见性和拾取：

```sh
NSH_RENDER_FORCE_DEVICE_LOST=30 nsh run -v examples/dcc-demo       # destroy the device after frame 30
NSH_RENDER_FORCE_SETUP_FAILURE=2 nsh run -v examples/dcc-demo      # fail the first recovery retry
NSH_RENDER_FORCE_HIDDEN=180,destroy nsh run -v examples/dcc-demo   # macOS: hide for 180 of every 360 ticks
NSH_RENDER_PICK_AT=0.5,0.45 nsh run -v examples/dcc-demo           # log the scene's CPU pick at a position
```

## 仓库结构

| Crate | 职责 |
| --- | --- |
| `crates/nsh-render` | Facade：重导出契约，把后端和平台配对（`register_component`、`register_wgpu`、`register_source`） |
| `crates/nsh-render-core` | 后端中立的契约：场景词汇、frame-source 与 presenter 接缝、选项、输入、统计、wire 协议 |
| `crates/nsh-render-wgpu` | wgpu 后端：设备域、worker、目标池、presenter、拾取、恢复 |
| `crates/nsh-render-scene-wgpu` | 把场景词汇录到 wgpu 上，原生 worker 与 web presenter 共用 |
| `crates/nsh-render-cpu` | 软件后端及其基准图测试 |
| `crates/nsh-render-component` | 与平台无关的宿主规则：属性、捕获、事件转发、指针适配 |
| `crates/nsh-render-macos` | macOS 组件：视图、presenter、display link 时钟、输入 |
| `crates/nsh-render-windows` | Windows 组件：presenter、DirectComposition、时钟线程 |
| `crates/nsh-render-web` | 离屏 WebGPU presenter |
| `examples/dcc-demo` | 示例：一个 TSX 工作区加上 `native/` 里的 Rust crate |

## 文档

- [docs/architecture.md](docs/architecture.md)：crate 边界、frame-source 契约、场景词汇、GPU 生命周期、wire 协议。
- [docs/roadmap.md](docs/roadmap.md)：每一块的进度。
- [examples/dcc-demo](examples/dcc-demo)：示例。
