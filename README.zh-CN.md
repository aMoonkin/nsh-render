[English](README.md) | [简体中文](README.zh-CN.md)

# nsh-render

一个进行中的原生渲染扩展，为 [Native Shell](vendor/nsh) 提供原生渲染能力。它有两种用法，应用选其一：用与后端无关的 `Scene` 描述一帧、让框架负责渲染；或者自带渲染器，
通过 `FrameSource` 接缝把帧交给 NSH。无论哪种，原生组件、渲染 worker、目标池、输入传输和呈现
都由 NSH 负责。

## 两种用法

| 你手上是… | 实现 | 注册 |
|---|---|---|
| 没有渲染器，或者想用框架自带的 | `Scene`：一帧画什么 | `register_component` |
| 自带渲染器（Vulkan、Metal、自研引擎） | `FrameSource`：帧从哪里来 | `register_source` |

两种都只需要一个依赖（`nsh-render`），以及在应用的 `#[native_components(...)]` 函数里一次注册调用。
两个契约互不相交：`FrameSource` 里不会出现场景、draw id 或任何后端类型；场景词汇里也不会出现设备、
交换链或平台。

### 简单模式：描述一个场景

`Scene` 描述一帧要画什么——清屏色、一个相机、一盏方向光、带 flat 或 lambert 材质的三角网格、线段——
由框架负责渲染（原生平台上是 wgpu，测试里是软件光栅器）。拾取也是词汇的一部分：
`frame.pick(request_id, position)` 记录一次拾取，答案经 `Scene::picked` 带回落点下的 `DrawId`。

```rust
use nsh_render::prelude::*;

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
        // 属性、命令、动画和输入按顺序到这里。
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

```rust
let mut options = RenderOptions::default();
options.sample_count = 4; // 是一个请求：后端可以授予更少
nsh_render::register_component(components, "app.viewport", options, MyScene::new);
```

`examples/dcc-demo` 从头到尾就是这个模式。

### 自带渲染器

`FrameSource` 为每个视图产出 `nsh_render::Frame`：任何平台都可以是 CPU 像素，Apple 平台上是
IOSurface，Windows 上是共享 NT 纹理。宿主拥有视图和 presenter；源拥有设备、资源，以及（除非它选择
被驱动）自己的循环。

```rust
use std::sync::Arc;

use nsh_render::{
    AttachedView, FrameClock, FrameSource, PhysicalSize, SourceCapabilities, SourceView,
    ViewBinding,
};

struct MyEngine; // 你自己的 Vulkan/Metal/自研渲染器

impl FrameSource for MyEngine {
    fn capabilities(&self) -> SourceCapabilities {
        // 任何平台都能交 CPU 帧；IOSURFACE / SHARED_TEXTURE 取决于平台
        // 是否支持呈现。
        SourceCapabilities::default()
    }

    fn clock(&self) -> FrameClock {
        FrameClock::Pushing // 由你的渲染器拥有循环
    }

    fn id(&self) -> u64 {
        1
    }

    fn attach(&self, binding: ViewBinding) -> AttachedView {
        // 把引擎的循环启动（或改指向）这个视图。每一帧它：
        //   1. 等到视图可见且非空，
        //   2. 调 `binding.outlet.acquire()` 取一个 lease（没有就跳过），
        //   3. 渲染进自己拥有的图像，
        //   4. 把 lease 和帧一起交给 `binding.outlet.deliver(lease, frame)`。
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
nsh_render::register_source(components, "app.viewport", MyEngine::new());
```

- `FrameClock::Driven` 表示由 NSH 驱动你（`tick(now, interval)`），内置的 wgpu 后端就是这样；
  `Pushing` 表示平台只报告可见/隐藏、尺寸和缩放，你的循环有帧就交。
- lease 就是背压：pushing 源最多只能领先 presenter 一个池子的槽位数；隐藏或零尺寸的视图不会收到任何工作。
- 裸的 frame source 不会收到业务更新或输入（`updates: None`），也没有拾取；那些属于场景层。
- 能力、lease 和释放规则就是契约，细节见 `docs/architecture.md` 的 “Frame sources” 一节。

## 当前垂直切片

- 与后端无关的 `SceneUpdate`、原生输入、有界更新队列与帧。
- 与后端无关的场景词汇（`nsh_render_core::scene`）：`Scene` 用绘制列表描述一帧——带
  flat 或 lambert 材质的 mesh、线段、相机、光源与清屏色——全部使用普通数组，不提及任何
  渲染 API。`nsh-render-cpu` 是同一套 seam 的确定性软件实现：每个视图一个 worker 线程，
  带深度测试地光栅化为预乘 RGBA8，并用一张提交到仓库的黄金图测试证明该词汇无需 GPU
  后端也能正确渲染。同一场景也能通过 `NeutralScene` 在 wgpu 上运行；渲染器
  `nsh-render-scene-wgpu` 持有每种着色模式一个 pipeline、一条线段 pipeline、深度缓冲、
  每次绘制的 uniform 槽和 mesh 缓存，只接收原始 wgpu 句柄，可在 wasm32 与 Windows 上
  构建，由 native worker 和 web presenter 共用。另一个测试在两种后端上渲染它并在容差内
  比较像素。
- 与后端无关的 `RenderOptions`（请求的采样数与 adapter 偏好），由 `register_component`
  转换成后端的设备选项，应用注册视口时不再需要命名 device domain；`register_component`
  接收中性的 `scene::Scene` 并在内部包装成 `NeutralScene`。需要业务事件（例如点击选中
  物体）的场景在 `Scene` 旁实现 `SceneEvents`。`register_wgpu` 仍是自定义 `WgpuScene`
  的后端相关逃生通道。在 Windows 上 wgpu 后端默认使用 D3D12，因为合成 presenter 通过
  自己的 D3D11/D2D 设备打开渲染器共享的纹理；`WgpuOptions::backends` 可覆盖该策略。
- 场景层之下的公开 frame-source 契约，面向自带渲染器（Vulkan、Metal、自研引擎）的集成：
  `FrameSource` 为一个视图产出 `Frame`，声明自己的能力（可产出的帧种类、首选呈现方式、
  格式与色彩空间——CPU 回读始终可用）和时钟模式：driven（由平台 tick）或 pushing（渲染器
  拥有自己的循环，在 outlet 的额度内呈现，绝不会超过 presenter 的释放速度）。平台 host 只消费
  这套契约、不接触其上的场景层；wgpu 后端经由 `RuntimeSource` 跨越它，`register_source`
  是裸 source 的注册入口。见 [docs/architecture.md](docs/architecture.md) 的 *Frame sources*
  一节。
- 以 AppView 为作用域的 `WgpuDeviceDomain`：在场景 worker 上懒初始化，共享 Device/Queue，
  并提供带类型检查的资源缓存，用于 pipeline、buffer 及其他应用资源。
- 每个视图一个 wgpu worker：有序的场景更新、三个渲染/回读目标、背压与帧统计。
- 声明式的合并契约：属性与动画值按名字合并（后写覆盖先写），命令与输入保持顺序。
  通道或更新队列溢出时，一串丢弃收敛为每个过载 episode 一条错误，恢复时发
  `overloadRecovered` 报告丢弃数；`reset()` 清空待处理更新并通知场景，由应用重发
  自己的状态。
- 由 vsync 驱动的帧时钟：每个可见视图挂一颗 `NSView.displayLink`（macOS 14+），device
  domain 对同一 vsync 内的回调去重，再把一个 tick 扇出给所有可见 worker。On-demand（默认）
  每个 tick 最多渲染一帧，且只在 dirty 时；continuous 模式每个 tick 都渲染。不可见的视口
  （隐藏、最小化、被遮挡、不在任何屏幕上、零尺寸）收不到 tick，也不做任何工作；指针更新会在
  一个 vsync 内上屏。帧率上限可以在域级（`WgpuOptions::frame_rate`）和视口级（`frameRate`
  prop 覆盖之）设置。若时钟停摆，dirty 的 worker 会在约 50 ms 后照常渲染，所以死掉的
  display link 不会卡死视口。
- macOS `NativeComponent` 注册，转发完整输入：左、右、中及编号鼠标键及其按住状态、修饰键、
  ANSI 键位键盘（不含文字输入）、触控板 pinch 手势、指针 enter/leave、捕获，以及窗口失去
  key 状态时取消所有按住键——外加 resize 与 DPI。
- 有界的设备恢复：设备丢失、帧完成失败、或 `setup`/`render` 失败都会重启 worker 的设备代际
  （`teardown` → 退避 → 新建 adapter/device → `setup` → 重建目标池），采用指数退避，重试
  次数耗尽后给出终止性错误。场景的 CPU 状态保留，被取代代际的帧在 presenter 处丢弃，应用先
  收到 `error`，随后再收到 `deviceReady` 与 `deviceRecovered`。
- Metal 目标直接渲染进保留的、带 sRGB 标记的 IOSurface，作为 `CALayer.contents` 显示；这条
  路径没有逐帧的 CPU 回读或像素拷贝。非 Metal 或 surface 分配失败时，回退到异步 RGBA8
  回读，生成 sRGB `CGImage`。
- 最终渲染目标的能力可协商、可查询：应用声明 `TargetPreference`，domain 一次性解析出实际
  授予的 `TargetCapabilities`（`WgpuContext::capabilities`）；请求与授予之间的任何落差都会
  由每个视口以一次 `targetChanged` 事件上报——携带请求值、授予的能力和原因——绝不静默替换。
  示例通过 `RenderOptions`（`sample_count`）请求了尚未实现的 4× MSAA，其状态栏显示实际
  授予的 1×。
- `frameStats` 携带运行时事实：当前实际生效的 presenter（`iosurface`、`sharedTexture`、
  `dmaBuf` 或 `readback`）、目标尺寸与字节数、目标池占用，以及每秒的 update / encode /
  present 耗时——回退到 CPU 回读不会被误认成零拷贝路径。
- `examples/dcc-demo` 采用标准 NSH 结构（TSX 应用加 `native/` Rust crate，详见下文）：两个
  视口共享一个 Metal device、pipeline 与 mesh buffer，同时各自保留独立的相机 uniform、深度
  和渲染目标。

Linux、移动端与直接原生后端是后续工作。Windows presenter 已经与窗口的 D3D11 设备共享
D3D12 纹理，并经 DirectComposition visual 上屏，帧不再经过 CPU 拷贝；CPU 回读仅作回退。这些 crate 处于 0.1：公开 Rust API 在同一 minor 版本内只做增量变更；
任何破坏性变更都会单列并给出迁移路径。TSX wire 协议（prop、command、event 的名字与 payload）
是活契约，不会静默变更。示例 native 路径的
点击选中是运行时拾取：场景在下一帧记录点击，后端只为该帧渲染 id pass 并异步读回所需的
那个 texel——这是真实的 GPU 拾取，但仍然没有 ray casting 或 BVH。场景保留 CPU 射线
测试，作为 web host 使用的兜底。

从当前切片到可靠渲染组件的工程路线图记录在 [docs/roadmap.md](docs/roadmap.md)。

## DCC 示例

示例遵循标准 NSH 应用结构。`examples/dcc-demo/App.tsx` 构建工作区——顶栏、上下两个视口、
右侧带按钮的属性与显示面板，以及状态栏——并用
`nativeComponent<Props, Events>("dcc.viewport", ...)` 声明视口。
`examples/dcc-demo/native/` 是应用的 Rust crate，它唯一的渲染依赖是 `nsh-render` 门面。
门面是唯一把后端与平台配对的 crate：平台 crate 只依赖 `nsh-render-core` 契约，
wgpu 后端实现该契约，两者互不相识。
它的根 `native/src/lib.rs` 声明 `#[native_module("dcc-demo/native")]`，即应用的 UI set
（其中注册了 web 构建用来呈现的 `WebHost` class，见下文），以及
`#[native_components(macos)]`，后者用与后端无关的 `RenderOptions` 和中性的场景调用
`nsh_render::register_component(components, "dcc.viewport", options,
|| scene::Scene::new(scene::Picking::Runtime))`，由门面构建视口共享的 device domain
并把场景包装成 `NeutralScene`。`native/src/scene.rs` 存放两条呈现路径共用的场景：cube
与地面网格、orbit 相机、输入处理、拾取模式和一帧的绘制列表。它不持有 GPU 资源，也没有
shader；适配器的 `SceneEvents` 实现转发场景排队的事件。TSX 与场景共享的协议名
（props、commands、events）在 `native/src/protocol.rs`。`native/src/hosts/web.rs` 通过
`WebRenderHost::render_scene` 渲染同一场景；native 路径不再需要应用侧 host 模块，由门面的
注册直接驱动中性场景。native 视口通过运行时拾取（`Picking::Runtime`）：场景用
`Frame::pick` 记录点击，后端只为该帧渲染 id pass 并异步读回一个 texel，`Scene::picked`
把 `DrawId` 映射回 cube。web host 使用场景自身的 CPU 射线兜底（`Picking::Local`），
因为它的指针协议只携带增量而不是位置；`NSH_RENDER_PICK_AT` 也走这条兜底路径。

两半之间使用原生组件协议。`turntable`、`paused`、`frameRate` 和 `shading` 这些 prop 以
`SceneUpdate::Prop` 到达；`paused` 同时停止视图的连续重绘，因此暂停的视口只呈现其更新导致的
帧，而 `frameRate` 为本视口的帧率设上限（覆盖域级的 `WgpuOptions::frame_rate` 兜底）。
`ref.command("resetCamera")` 以 `SceneUpdate::Command` 到达。指针与滚轮输入以
`SceneUpdate::Input` 到达，不经过 JavaScript 往返。场景把 `selectionChanged` 和
`cameraChange` 排入队列，由适配器通过 host 的 sink 转发。结果通过 `cx.emit` 回传：`deviceReady`
（domain id、backend 和设备代际）、`deviceRecovered`（重启后的代际、尝试次数和原因）、
`overloadRecovered`（一个过载 episode 丢弃了多少更新）、`selectionChanged`、`cameraChange`、
`frameStats`（submitted/displayed/coalesced/rendered
的帧数、收到的 tick 与各跳过原因的计数、tick 间隔和实测有效帧率——状态栏显示该帧率）以及
`error`。像素从不经过 JavaScript；由 presenter 呈现。在示例日志中，两个视口报告相同的
device domain id 和 Metal backend，并且都打出 "render target presentation: IOSurface
(BGRA8Unorm)"。

## Windows 可见性

macOS 会逐视图报告可见性，因此隐藏或被遮挡的视口不会收到 tick，也不做任何工作。NSH 的 Windows
host 没有逐视图的可见性回调，所以 Windows 的时钟是 **domain 级的 paint gate**：每个设备域一个
时钟线程，只要该域的任一视口在最近 500 ms 内绘制过就持续发 tick。一个正在绘制的域里被遮挡的视口
仍可能收到 tick；逐视图可见性需要 host 提供回调，属于后续工作。

## 帧时钟与可见性（macOS）

每个可见视口挂一颗 `NSView.displayLink`（要求 macOS 14 或更高），共享的 device domain 是
唯一的逻辑时钟：它把属于同一 vsync 的 link 回调去重——显示器上的每个视图都会各自触发——再把
一个带时间戳的 tick 扇出给所有可见 worker。tick 之间，worker 阻塞在自己的 channel 上而不是
轮询，因此空闲的 on-demand 视口没有唤醒成本，不可见的视口（隐藏、最小化、被完全遮挡、不在任何
屏幕上、app 被隐藏、或零尺寸）收不到 tick，也完全不渲染、不占 GPU；重新显示后的第一个 tick
就会再画。On-demand（默认）每个 tick 最多渲染一帧且只在 dirty 时；`paused: false` 运行
continuous 模式，每个 tick 都渲染。指针输入把 worker 标记为 dirty，下一个 tick 画出它，所以
输入在一个 vsync 内得到响应——而不是在已经在显示的那一帧内。若某个 tick 发现所有目标槽位仍被
显示侧占着，这一帧不会丢：渲染保持挂起，并按完成轮询的节奏（4 ms）重试，于是 vsync 中途释放
的槽位会被立即使用，只有更新的 tick 才会取代它。每个活跃 worker 每秒在 `-v` 下打一行
`pacing`：各计数的增量、busy tick 被哪种槽位状态挡住，以及从 tick 到槽位可复用的各阶段平均与
最坏耗时。

帧率上限分两级：`WgpuOptions::frame_rate` 是域级兜底，视口的 `frameRate` prop 覆盖它。域会
向 AppKit 请求可见视口中最高的那个帧率，worker 也会跳过比自身上限更早到达的 tick。跳过会统计
在 `frameStats` 中（`skippedInvisible`、`skippedCapped`、`skippedBusy`，与 `ticks`、
`rendered`、tick 间隔和实测 `effectiveRate` 并列）。丢失或被替换的设备会通过一条 wake 消息
立即通知到哪怕隐藏中的 worker，因此设备恢复在隐藏时也仍然有效。

## Web MVP：WebAssembly 中的 WebGPU

NSH 的 web 运行时没有原生组件，所以 `nativeComponent("dcc.viewport")` 在那里只是一个空盒子。
Web MVP 改为通过 NSH 的 `<Image>` 呈现同一场景。`native/src/hosts/web.rs` 在应用的
UI set 中注册一个 `WebHost` class；该 class 每次调用用 wgpu 的 WebGPU 后端
（`crates/nsh-render-web`）离屏渲染一帧，回读成 RGBA8 像素并返回
`data:image/png;base64,` URL。`App.tsx` 每个视口保留一个实例，在 turntable 运行时（或输入、
布局、prop 变化使场景 dirty 时）每个动画帧 await 一次 `render(width, height, time)`，把结果
设为 image 的 `src`。image 视图会一直显示最后解码完成的帧，直到下一帧解码完成，因此呈现不会
在帧之间变黑。场景就是与 native 路径共享的 `native/src/scene.rs`，web 呈现用与 native worker
相同的 `SceneRenderer` 绘制它，所以几何、相机和着色模式都一致。

这是 WebGPU-in-WebAssembly 变体；CPU 光栅化回退没有用上。开发机器上的 headless Chrome 提供了
真实的、由 Metal 支撑的 WebGPU adapter。

```sh
AR_wasm32_unknown_unknown="$HOME/.rustup/toolchains/1.98.1-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/bin/llvm-ar" \
CC_wasm32_unknown_unknown=clang \
  nsh run --target web examples/dcc-demo
```

前置条件：`wasm32-unknown-unknown` rust target、`llvm-tools` rustup component（提供上面用到的
`llvm-ar`；较新的 Apple clang 已能把 C 编译到 wasm32），以及与运行时记录的版本匹配的
`wasm-bindgen-cli`（当前是 `cargo install wasm-bindgen-cli --version 0.2.130`）。AR/CC
覆盖项把 CLI 指向该归档器和支持 wasm 的 clang。该命令构建 web 运行时（含 wasm-bindgen）、
启动开发服务器并打印应用地址；用支持 WebGPU 的浏览器打开它。

真实可用的部分：同一个 cube 与网格的 WebGPU 渲染、material 与 normal 两种着色模式、拖拽
orbit、滚轮缩放与双指 pinch 缩放（视口的 `onWheel` 在鼠标滚轮或触控板滚动时缩放；Safari 之外
的浏览器把触控板 pinch 报告为 Ctrl + wheel，带 `modifiers.control` 到达并同样缩放）、面板
按钮（reset camera、暂停/恢复 turntable、颜色模式）、点击选中，以及实时状态行（相机、帧数、
渲染尺寸、实测帧率）。

受限的部分：每个视口各持有一个 WebGPU device（没有共享 device domain）；每一帧都以 PNG
data URL 跨过去，所以帧率低于 IOSurface 路径——在开发机器上 924×313 时每视口约 53 fps；并且
必须支持 WebGPU——否则该 class 会以 `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` 拒绝，状态行显示
该错误。

### 从另一台机器打开示例

WebGPU 需要安全上下文（secure context），浏览器不会把
`http://<the-machine's-LAN-IP>:8791/` 当作安全上下文，而回环地址
`http://127.0.0.1:8791/` 是。用 LAN 地址打开时页面能加载，但视口保持空白，状态行报告
`Render error · ERR_FEATURE_UNAVAILABLE_ON_PLATFORM: no WebGPU adapter: … webgpu found no
adapters`。没有 WebGPU 的浏览器、或完全没有 GPU adapter 的平台，会显示同样的错误。

从另一台机器访问示例有两种方式：

- 在 dev server 前面放一个 HTTPS 端点。自签证书就够：浏览器警告一次，接受警告后 WebGPU 即可
  用。反向代理的实现不限；它必须转发到 `http://127.0.0.1:<the dev server's port>`，并透传
  开发会话使用的 WebSocket upgrade，否则页面永远连不上。
- 用 SSH 隧道转发到 dev server 的回环端口：

  ```sh
  ssh -N -L 18791:127.0.0.1:8791 user@host
  ```

  然后打开 `http://127.0.0.1:18791/`。回环地址本身就是安全上下文，不涉及证书。

## 运行

工作区使用 `vendor/nsh` submodule 及其固定的 Rust 1.98.1 toolchain。若 `nsh` CLI 在 PATH
上：

```sh
nsh run examples/dcc-demo
```

或直接通过 vendor 里的 CLI：

```sh
cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

在视口里 Alt+拖拽（或直接拖拽）orbit，中键拖拽 pan，滚轮或触控板 pinch 缩放，点击 cube
选中它，并用 NSH 面板重置相机、暂停 turntable 或切换 material/normal 颜色。

## 测试

```sh
scripts/verify.sh          # 完整本地验证；任何一步失败就以非零退出
scripts/verify.sh --quick  # 仅宿主机：fmt、clippy、测试、文档
```

`scripts/verify.sh` 依次运行格式化、`-D warnings` 的 clippy、workspace 测试、文档、
demo host 检查、Windows/wasm 交叉检查、demo 的 wasm 检查以及依赖方向检查（包括
`nsh-render-cpu` 只依赖契约、不依赖 `nsh-render-wgpu`）；每一步的日志在
`target/verify/`。软件后端的黄金图测试会在容差内比较
`crates/nsh-render-cpu/tests/golden/cube_on_grid_320x200.png`；只有在有意的渲染变更后
才用 `NSH_RENDER_CPU_UPDATE_GOLDEN=1 cargo test -p nsh-render-cpu --test golden` 重新
生成。在未锁屏的 GUI 会话里，`scripts/smoke-macos.sh` 会把 demo host 包进临时
`.app` 启动并把窗口截图写入 `target/verify/smoke-macos.png`；锁屏时它以 SKIP（退出码 2）结束。

要通过与 NSH 原生测试相同的 `cacheDisplayInRect:` 机制运行真实的 AppKit 渲染器并抓取窗口：

```sh
mkdir -p "$PWD/target"
NSH_RENDER_CAPTURE="$PWD/target/dcc-demo.png" cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

截图会在第 8 个已呈现帧之后写出（`NSH_RENDER_CAPTURE_AFTER=<serial>` 可以推迟它，因此一次
运行可以截取已稳定或已恢复的视口，而不是启动阶段的帧）。它走真实的 wgpu/Metal 管线和 AppKit
合成，不同于 headless 截图。

两个诊断开关可以在真实运行中验证设备恢复（默认都关闭；worker 在 spawn 时读取一次）：

```sh
# 在第 30 帧提交后立刻销毁设备；日志随后会出现 ERR_NSH_RENDER_DEVICE_LOST
# 错误、带新代际的第二次 deviceReady，以及 deviceRecovered——视口继续绘制。
NSH_RENDER_FORCE_DEVICE_LOST=30 nsh run -v examples/dcc-demo

# 让 worker 的第二次 setup 调用（第一次恢复重试）失败一次。
NSH_RENDER_FORCE_SETUP_FAILURE=2 nsh run -v examples/dcc-demo
```

第三个开关（仅 macOS，默认关闭）用于验证可见性调度：

```sh
# 每隔 180 个 tick，视口报告自己隐藏 180 个 tick 再恢复可见：日志显示这些
# 翻转，隐藏期间帧计数冻结（CPU 也是），并自行恢复渲染。带 `,destroy` 后缀
# 时还会在第一次隐藏时销毁设备，隐藏中的 worker 依然能恢复——日志会在没有
# 绘制任何帧的情况下出现 deviceRecovered。计数随 link 触发的 tick 推进，
# 所以窗口必须处于显示状态（最小化、被遮挡或锁屏时不会触发）。
NSH_RENDER_FORCE_HIDDEN=180,destroy nsh run -v examples/dcc-demo
```

第四个开关用于无人值守地验证点击拾取（不需要真的点击）：

```sh
# 在记录的第一帧对归一化位置 (0.5, 0.45) 运行场景自身的本地 CPU 射线
# 拾取，并打出 id（形如 `NSH_RENDER_PICK_AT picked id 1 at [x, y] ...`，
# 1 是 cube，0 是空白）。这是场景层的兜底路径，与运行时拾取相互独立。
NSH_RENDER_PICK_AT=0.5,0.45 nsh run -v examples/dcc-demo
```
