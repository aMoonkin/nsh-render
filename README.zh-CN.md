[English](README.md) | [简体中文](README.zh-CN.md)

# nsh-render

给 [Native Shell](vendor/nsh) 应用用的渲染视口。两条路：把已有的渲染器注册成 `Renderer`，把它的帧交给 NSH；或者用内置的 `Scene` 词汇描述一帧，由框架绘制。两种用法共用同一个宿主：视图、渲染 worker、帧目标、输入和呈现都归 NSH。

三条性质由这个分工直接带来，而且都能验：

- **零拷贝。** 完成的帧以 IOSurface（Apple 平台）或共享 D3D12 纹理（Windows）上屏，由 presenter 直接合成，像素不经过 CPU。`frameStats` 报的是这一帧实际走的路：`presentMode`，以及两条快路上恒为 0 的 `readbackBytes`。CPU 渲染器不会被这个数字掩盖——框架把它的像素写一次进同类表面，这一帧如实报成 `upload`。
- **跨平台同一套接口。** 同一份 `Renderer` 实现、同一个 `components!` 主体、同一段 TSX，在 macOS、Windows 和 web 上都挂出视口。平台代码在宿主 crate 里：应用不点名任何 `nsh-platform-*` crate，也不为这三个目标写 `cfg`。
- **开箱即用。** `nsh run examples/dcc-demo` 直接打开一个能用的视口：相机、灯光、网格、拾取和帧循环都由场景词汇提供，不需要自己建设备、交换链或呈现路径。`examples/minimal-source` 是最小的完整应用，一个 Rust 文件加一个 TSX 文件，三个平台是同一份代码。

![macOS 上的 dcc-demo：上下两个视口显示同一个场景，橙色立方体放在网格上，右侧面板可以重置相机、暂停转台和切换着色，下面还有实时的呈现统计。](docs/images/macos.png)

![同一个 demo 在浏览器里：同样的两个视口和面板，经 WebGPU 画布呈现，状态面板显示 60 fps。](docs/images/web.png)

两张截图分别是 macOS 上的 demo（两个视口共用一个场景，经 IOSurface 呈现）和浏览器里的同一场景（经 WebGPU 画布呈现）。

## 自带渲染器

`Renderer` 为视图产出 `Frame`。Apple 平台上它是 IOSurface（`Frame::Surface`），Windows 上是共享 D3D12 纹理（`Frame::Shared`），web 上是 CPU 像素（`Frame::Readback`）。原生平台上的 CPU 渲染器走框架提供的那一次上传——`nsh_render::cpu::surface`，Windows 上是 `cpu::shared`——它的帧和 GPU 引擎的帧走同一条呈现路径。宿主管视图和 presenter；源管设备、资源和自己的循环，除非它选择被驱动。注册用 `components!` 主体里的 `register_renderer`。

```rust
use std::sync::Arc;
use nsh_render::{
    AttachedView, Frame, FrameClock, Renderer, PhysicalSize, RenderFrame,
    SourceCapabilities, SourceView, ViewBinding,
};

struct Vulkan; // the engine the application already owns

impl Renderer for Vulkan {
    fn capabilities(&self) -> SourceCapabilities { SourceCapabilities::default() }
    fn clock(&self) -> FrameClock { FrameClock::Pushing }
    fn attach(&self, binding: ViewBinding) -> AttachedView {
        AttachedView::new(VulkanView::retarget(binding)) // the loop owns the rest
    }
}

struct VulkanView;

impl SourceView for VulkanView {
    fn set_visible(&self, visible: bool) { /* pause the loop */ }
    fn resize(&self, size: PhysicalSize) { /* rebuild the target */ }
    fn shutdown(&self) { /* stop producing for this view */ }
}

nsh_render::components!(fn register(components: &nsh_render::Components) {
    nsh_render::register_renderer(components, "app.viewport", Vulkan);
});
```

crate 的那个 `#[native_module]` 还要调用宏生成的 web 入口，让同一份注册到达页面：

```rust
#[native_module("app/native")]
fn native(registry: &mut Registry) {
    __nsh_render_components_web(registry);
}
```

web 上 TSX 通过 `RenderHost` 类和 `<Image>` 挂载注册的 source，每帧以 PNG 呈现。macOS 和 Windows 上则由生成的宿主把它接到原生视图。

循环在引擎内部：

```rust
let Some(lease) = outlet.acquire() else { continue }; // backpressure
let pixels = engine.render(size);
// CPU 引擎用框架的唯一一次上传；GPU 引擎交自己的 Frame::Surface（macOS）
// 或经自己的 TexturePool 交 Frame::Shared（Windows）。
let frame = nsh_render::cpu::shared(size, &pixels)?; // macOS 上是 cpu::surface
outlet.deliver(lease, frame);
```

原生构建里每个平台只有一种帧表示。`Frame::Readback` 只存在于 web，或仅供测试的 `readback-frames` feature 下，因此无法导出的 GPU 源会报错，而不是悄悄回读。

两个 trait 共六个方法（`Renderer` 三个、`SourceView` 三个），两个 struct、一次注册。没有 serial，没有 generation，没有 id，没有按平台的 cfg。必需的方法是 `set_visible`、`resize` 和 `shutdown`，它们决定产出与否。`id` 和循环细化（`set_continuous`、`set_frame_rate` 和 `set_scale_factor`）都有默认值，由库来回答更合适。`examples/minimal-source` 以一个 CPU 渐变在 macOS、Windows 和 web 上从头到尾跑通了这个形态。

有两个示例让接口不再只是测试夹具。`examples/vello-source` 用 `vello_cpu` 在 CPU 上光栅化矢量场景。`examples/vulkan-source` 带来真实的 Vulkan 设备（自己的 instance、管线和离屏图像），由自己的循环交付帧。macOS 上它渲染进通过 `VK_EXT_metal_objects` 导入的 `IOSurface`，把 Metal 支撑的 `Frame::Surface` 交给宿主；Windows 上它把图像导出为共享 D3D12 资源，用自己的 `TexturePool` 交付 `Frame::Shared`。两种情况下合成器显示时都不需要 CPU 拷贝，设备始终属于应用。

`FrameClock::Driven` 表示宿主调用 `tick(now, interval)` 时源才绘制，wgpu 后端就是这样。`Pushing` 表示源自己跑循环：产出前先取 lease，帧就绪后 deliver，最多领先 presenter 一个池子的槽位。视图隐藏或尺寸为零时收不到工作。

帧自身不带身份。每个 delivery 的身份由 outlet 盖上——视图的 serial，以及最近一次通过 `FrameOutlet::set_generation` 上报的 generation（只有会重建设备的渲染器才上报，在重建时）。源从不自己编号帧。属于已废弃设备代的帧永远到不了 presenter。

更新通道对任何 source 开放。`AttachedView::new(view).with_updates(sink)` 会收到该视图的 props、命令和输入，场景词汇的 scene 收到的也是这条流。只用 `new(view)` 则宿主丢弃它们。拾取归 source 自己。契约里的 `Pick` 和 `DrawId` 属于场景词汇。两个契约互不相交。`Renderer` 看不到场景、draw id 和后端类型，场景词汇也不提设备和平台。

## 描述场景

场景收到按序到达的更新（属性、命令、动画和输入），每帧被问一次画什么：清屏色、一个相机和一盏方向光，三角网格（flat 或 lambert 材质），还有线段。`Frame::draw` 返回 `DrawId`，`Frame::pick(position)` 记录一次拾取并返回 frame 分配的 id，结果从 `Scene::picked` 回来。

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
    fn update(&mut self, update: RenderUpdate) -> Result<(), RenderError> {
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
```

实现 `Scene`，然后在 crate 根部用一个 `components!` 主体在两个原生平台上注册：

```rust
nsh_render::components!(fn register(components: &nsh_render::Components) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut options = RenderOptions::default();
        options.sample_count = 4; // a request; the backend may grant less

        nsh_render::register_scene(components, "app.viewport", options, MyScene::new);
    }
});
```

宏会展开成生成宿主调用的两个按平台划分的 `#[native_components(...)]` 入口，以及 crate 的 `#[native_module]` 调用的一个 web 入口。应用不点名任何 `nsh-platform-*` crate，也无需额外导入，`nsh-core` 因 `#[native_module]` 已是它的依赖。场景注册只有原生版本（`register_scene` 还没有 web 分支），所以放在 `#[cfg]` 里。demo 的 web 路径用它自己的 `WebHost` 类。

TSX 侧用 `ts/render-component.ts` 里的 `renderComponent("app.viewport", { props, events })` 声明视口。它把宿主自己的 props（`paused`、`frameRate`）和事件（`deviceReady`、`deviceRecovered`、`overloadRecovered`、`targetChanged`、`frameStats`、`error`）并进声明，共享协议只写一次。`examples/dcc-demo` 完整走了这条路。

自带渲染器的视口也能挂到 web 上。传 `module`（应用 set 的 specifier），并把该 set 按副作用导入一次，打包后的构建才会保留它。web 上 helper 解析 set 的 `RenderHost` 类，通过 `<Image>` 呈现注册的 source。macOS 和 Windows 上 `module` 和这行导入都是空操作。`examples/minimal-source` 是可直接运行的例子：

```tsx
import "minimal-source/native";

const Viewport = renderComponent("app.viewport", {
  module: "minimal-source/native",
});
```

## 与其他方案的区别

六个栈用同一份契约画同一个场景：本 crate、egui、Qt Quick、Slint、Tauri 和
Electron（[nsh-bench](https://github.com/aMoonkin/nsh-bench) 里是测试装置、各栈
适配器和运行记录）。决定排序的是两个问题，都不是帧率。

**帧属于谁。** 本 crate 呈现的帧来自应用自己的渲染器：自己的实例、自己的循环、
自己的显存，以 macOS 的 IOSurface 或 Windows 的共享 D3D12 纹理交出。Electron
接不了这种帧：它属于 Chromium 的 GPU 进程，原生渲染器只能走离屏渲染再加一个由
应用自写的合成器，而且 Chromium 会先在内部拷一份画布。Tauri 根本没有离屏通道：
渲染器画在窗口里，上面叠一层透明 webview；两层确实能正确合成，但焦点在两者之间
是分裂的。

**边界的代价。** 在 macOS 上把一个**独立进程**中、**外部 Vulkan 设备**产出的帧
交进来（`examples/vulkan-source` 就是这么做的）：

| 集成方式 | 每帧拷贝 | 拷贝次数 | 适配层耗时（中位数） |
| --- | ---: | --- | ---: |
| `Frame::Surface` 直接作为图层内容（本 crate） | 0 | 0 | 0.06 ms |
| egui：IOSurface 经 wgpu 的 HAL 导入为 Metal 纹理 | 0 | 0 | 0.47 ms |
| Qt Quick：IOSurface 转 CPU 图像，再走 RHI 上传 | 3.7 MB | 下行 + 上行 | 1.09 ms |
| Slint：IOSurface 转 CPU 图像，再走 GL 上传 | 3.7 MB | 下行 + 上行 | 2.56 ms |

在同一个设备内，这四者都是零拷贝，每次绘制的开销相差约 3 倍以内（wgpu 系列
146–151 ns，Slint 与 Qt 428–486 ns），所以帧一旦进了设备，成本是对齐的。差别在
于帧来自框架之外的设备时要付多少：两个栈免拷贝，两个栈每帧都付。

**合成带来什么。** 帧是一个图层，因此位置、圆角裁剪、透明度和变换由系统施加，
不需要重画；被遮挡的视口会停止呈现：实测被完全遮挡时为 0 帧，而 Slint 与 Electron
的循环还在跑（77 帧、76 帧）。同一次合成测试还发现 Qt 的圆角裁剪实际是矩形，以及
Tauri 的 webview **确实**能给原生内容上色——那里分裂的是焦点，不是混合。

**本 crate 不占优的地方。** 场景词汇每次绘制要 8–20 µs，而 wgpu 系列是
146–151 ns，因为它为每次绘制克隆并重建网格键：60 Hz 的一帧里，pushing 源能放
1,024 个立方体，driven 源只有 56 个，而 egui 是 90,109 个。瓶颈不在接缝，而在
渲染器和 driven presenter——这两点报告里都是实测，不是推测。

方法、各栈合成能力对照表、延迟数据和有效性威胁都在
[报告](docs/design/render-integration-benchmark-results.md)里；测试装置与全部运行
记录在 [nsh-bench](https://github.com/aMoonkin/nsh-bench)。


## 平台

- macOS：wgpu 后端用 Metal 渲染进保留的 IOSurface，作为图层的 contents 显示。每个视图有自己的 display link，带可见性调度和帧率上限。无法成为 IOSurface 的目标会报错；CPU 源的像素由框架上传（`upload`）。
- Windows：wgpu 后端用 D3D12 渲染进共享纹理，经 DirectComposition visual 合成。worker 由 paint gate 时钟驱动。无法成为共享纹理的目标会报错；CPU 源的像素由框架上传（`upload`）。
- Web：场景词汇用 WebGPU 渲染到离屏目标，回读成 PNG 字节并通过 Blob URL 显示。宿主走的是和原生平台相同的 renderer 接口——一个交给只依赖 core 的 presenter 的 `RuntimeSource`，由 `requestAnimationFrame` 时钟驱动。裸 `Renderer` 也走同一个 presenter。应用的 `components!` 注册经 crate 的 `#[native_module]` 到达页面，`renderComponent` 通过 `RenderHost` 类和 `<Image>` 挂载每个视图。
- 测试：`nsh-render-cpu` 软件光栅器绘制同一套场景词汇。

输入是指针、修饰键和键盘（没有文本输入），macOS 上另有触控板 pinch。运行时拾取、`frameStats` 统计、设备丢失恢复和 PNG 捕获在原生平台上可用。

## 限制

- 没有 Linux presenter。`FrameKinds::DMA_BUF` 已经声明，但没有 `Frame` 携带它，也没有东西呈现它。
- 没有移动端目标。
- 原生 presenter 只显示零拷贝帧：Apple 平台是 IOSurface，Windows 是共享 D3D12 纹理。GPU 源必须交其中一种（`Frame::Surface`，或 `Frame::Shared` 加自己的 `TexturePool`），`examples/vulkan-source` 两种都演示了。CPU 源用 `nsh_render::cpu::surface` / `cpu::shared`，也就是框架的唯一一次上传，报告为 `upload`。`Frame::Readback` 只存在于 web，或仅供测试的 `readback-frames` feature 下；无法导出的目标会报错，绝不悄悄回读。
- 场景词汇很小，没有 MSAA（请求 4x 会被授予 1x，并报告为降级），也没有纹理、混合、多 pass 和自定义着色器。逃生门是 `register_wgpu_scene` 配 `WgpuScene`。
- 性能数据公开自一台机器、一个场景和六个栈（[报告](docs/design/render-integration-benchmark-results.md)）；`scripts/verify.sh` 仍是正确性检查。
- 可见性是 domain 级的 paint gate：被遮挡的视口在 domain 仍在绘制时照样渲染。组合视口在设备丢失后不会重建自己的设备。
- Web 上每个场景视口有自己的 WebGPU 设备，每帧以 PNG 回读呈现。没有 id pass，拾取一律返回空，demo 靠自己 CPU 侧的近似做选中。设备丢失后还不会重建设备（后续任务“web device-loss recovery”）。

## 运行示例

工作区用 `vendor/nsh` 子模块和它固定的 Rust 1.98.1 工具链。`nsh` 在 `PATH` 上：

```sh
nsh run examples/dcc-demo
```

或者走 vendored CLI：

```sh
cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

Windows 上是同一条命令。拖拽或 Alt+ 拖拽旋转，中键拖拽平移，滚轮或触控板 pinch 缩放，点击立方体选中它。面板可以重置相机、暂停转台，并在 Lambert 和 flat 着色之间切换。

### Web

```sh
AR_wasm32_unknown_unknown="$HOME/.rustup/toolchains/1.98.1-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/bin/llvm-ar" \
CC_wasm32_unknown_unknown=clang \
  nsh run --target web examples/dcc-demo
```

需要 `wasm32-unknown-unknown` 目标、`llvm-tools` rustup 组件（上面的 `llvm-ar` 来自它），还要和 vendored CLI 版本一致的 `wasm-bindgen-cli`（目前是 `0.2.129 `）。

WebGPU 要求安全上下文。回环地址算，局域网地址不算。从另一台机器访问时，先隧道到服务器的回环端口：

```sh
ssh -N -L 18791:127.0.0.1:8791 user@host
```

然后打开 `http://127.0.0.1:18791/`。

## 验证

```sh
scripts/verify.sh          # the full local matrix
scripts/verify.sh --quick  # fmt, clippy, tests and docs only
scripts/check-apps.sh      # 用 nsh 检查并打包两个示例
```

`verify.sh` 完整跑一遍是 21 步：格式化和 clippy（`-D warnings`），workspace 测试和文档构建，demo host 检查，facade 的 feature 矩阵，Windows 和 wasm 交叉检查，依赖方向检查，以及应用检查。`cargo test --workspace` 报告 184 个测试。每步的日志在 `target/verify/` 下。

应用检查用 NSH CLI 对两个示例做类型检查和打包。CLI 依次从 `$NSH`、`PATH`、`vendor/nsh/target/debug/` 找。都没有就跳过，因为构建 vendored CLI 本身是一次完整的 Rust 构建。

渲染测试不需要窗口：

```sh
cargo test -p nsh-render-cpu --test golden           # the software backend against a committed image
cargo test -p nsh-render-wgpu --test neutral_parity  # wgpu and the software backend draw the same scene
cargo test -p nsh-render-wgpu --test pick_parity     # both backends pick the same draw
```

有意改动渲染结果后，用 `NSH_RENDER_CPU_UPDATE_GOLDEN=1 cargo test -p nsh-render-cpu --test golden` 重新生成基准图。

两个脚本跑真实路径，都需要解锁的 GUI 会话：

```sh
scripts/smoke-macos.sh   # the demo in a temporary .app, captured to target/verify/smoke-macos.png
scripts/smoke-web.sh     # headless Chrome over CDP, captured to target/verify/smoke-web.png
```

锁屏时 `smoke-macos.sh` 以状态码 2 退出。

`smoke-web.sh` 驱动的是 demo。裸 source 这条路径可以单独打包验证。`nsh package --target web examples/minimal-source` 会构建应用的 web runtime，打包后的页面通过 `<Image>` 呈现 source 的帧。打包构建只保留被静态导入引用的东西，所以应用要按副作用导入自己的 UI set。

抓取真实 Metal 管线和 AppKit 合成结果：

```sh
NSH_RENDER_CAPTURE="$PWD/target/dcc-demo.png" \
  cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

捕获在第 8 个提交的帧之后写出，`NSH_RENDER_CAPTURE_AFTER=<serial>` 可以推迟。四个诊断开关分别演练恢复、可见性和拾取：

```sh
NSH_RENDER_FORCE_DEVICE_LOST=30 nsh run -v examples/dcc-demo       # destroy the device after frame 30
NSH_RENDER_FORCE_SETUP_FAILURE=2 nsh run -v examples/dcc-demo      # fail the first recovery retry
NSH_RENDER_FORCE_HIDDEN=180,destroy nsh run -v examples/dcc-demo   # macOS: hide for 180 of every 360 ticks
NSH_RENDER_PICK_AT=0.5,0.45 nsh run -v examples/dcc-demo           # log the scene's CPU pick at a position
```

### 持续集成

每个 pull request 和每次推送到 `main`，GitHub Actions 都会跑这套矩阵：Linux 和 Windows 在托管 runner 上跑 `scripts/verify.sh --quick --portable` 和 Windows 的原生编译检查。macOS 那一半（需要真实 Metal 设备的 workspace 测试、macOS presenter 和完整 clippy）跑在 self-hosted runner 上。

这个 runner 只接受仓库 owner 的提交（`github.actor == github.repository_owner`）。self-hosted runner 会执行它检出的任何代码，所以 fork 的 pull request 只留在托管 runner 上。

## 仓库结构

| Crate | 职责 |
| --- | --- |
| `crates/nsh-render` | Facade：重导出契约，把后端和平台配对（`components!`、`register_scene`、`register_wgpu_scene`、`register_renderer`） |
| `crates/nsh-render-core` | 桥接契约：renderer 与 presenter 接口、更新、输入、统计、wire 协议 |
| `crates/nsh-render-runtime` | 托管契约：`Runtime`、`RuntimeSource`、选项、回读 |
| `crates/nsh-render-scene` | 起步场景词汇：`Scene` 及其绘制清单 |
| `crates/nsh-render-wgpu` | wgpu 后端：设备域、worker、目标池、presenter、拾取、恢复 |
| `crates/nsh-render-scene-wgpu` | 把场景词汇录到 wgpu 上，原生 worker 与 web runtime 共用 |
| `crates/nsh-render-cpu` | 软件后端及其基准图测试 |
| `crates/nsh-render-component` | 与平台无关的宿主规则：属性、捕获、事件转发、指针适配；原生与 web 共用 |
| `crates/nsh-render-macos` | macOS 组件：视图、presenter、display link 时钟、输入 |
| `crates/nsh-render-windows` | Windows 组件：presenter、DirectComposition、时钟线程 |
| `crates/nsh-render-web` | Web 宿主：presenter、`Components` source 表、`RenderHost` 类；`renderer` feature 加上 WebGPU 场景 runtime |
| `examples/dcc-demo` | 示例：一个 TSX 工作区加上 `native/` 里的 Rust crate |
| `examples/minimal-source` | 只走桥接的应用：一个视口、一个 driven 的 CPU 源，跑在 macOS、Windows 和 web 上 |
| `ts/render-component.ts` | 每个应用共用的视口协议，以及 web 挂载 helper，一个模块 |

## 文档

[docs/architecture.md](docs/architecture.md) 讲 crate 边界、renderer 契约、场景词汇、GPU 生命周期和 wire 协议。[docs/roadmap.md](docs/roadmap.md) 记录每一块的状态。示例在 [examples/dcc-demo](examples/dcc-demo)。
