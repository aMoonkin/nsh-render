<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/nsh-render-mark-dark.webp">
    <source media="(prefers-color-scheme: light)" srcset="docs/brand/nsh-render-mark-light.webp">
    <img width="96" height="96" alt="nsh-render" src="docs/brand/nsh-render-mark-light.webp">
  </picture>
</p>

<h1 align="center">nsh-render</h1>

<p align="center">
  <a href="README.md">English</a> | <a href="README.zh-CN.md">简体中文</a>
</p>

面向 [Native Shell](https://github.com/longbridge/nsh) 应用的渲染视口框架。它提供两种接入方式：将自有的渲染引擎注册为 `Renderer` 并把帧交给 NSH 呈现，或者使用内置的 `Scene` 场景词汇描述画面，由框架负责绘制。无论哪种方式，视图管理、渲染 worker、帧目标、输入分发与上屏呈现均由同一个 NSH 宿主统一接管。

这一分工直接带来三个可验证的核心特性：

- **零拷贝上屏**：完成的帧在 Apple 平台（macOS 与 iOS）通过 `IOSurface`、在 Windows 平台通过共享 D3D12 纹理直接交由 presenter 合成，像素全程不经过 CPU。`frameStats` 会如实反映每一帧的实际通路（`presentMode`），在两条硬件快路上 `readbackBytes` 恒为 `0`。对于 CPU 渲染器，框架也不会掩盖开销——它会将像素单次写入同类表面，并将该帧如实标记为 `upload`。
- **跨平台统一接口**：同一份 `Renderer` 实现、同一个 `components!` 宏声明以及同一段 TSX 代码，即可在 macOS、Windows、Linux、iOS 和 web 上挂载视口。所有平台相关实现均封装在宿主 crate 中，应用层无需显式引入任何 `nsh-platform-*` 依赖，也无需为各目标编写 `#[cfg]` 条件编译。
- **开箱即用**：运行 `nsh run examples/dcc-demo` 即可启动完整可用的 3D 视口，相机、灯光、网格、拾取与帧循环均由场景词汇开箱提供，无需手动创建图形设备、交换链或呈现管线。`examples/minimal-source` 则展示了一个完整的跨平台最小应用（仅包含一个 Rust 文件和一个 TSX 文件）。

![多后端实时渲染效果展示：外部 Vulkan 引擎（0 拷贝 IOSurface）、vello_cpu 2D 矢量源（单次上传）、内置 4x MSAA 实例化 3D 场景，以及按需生成的 R32Uint Object ID 与 Rgba8Unorm 表面法线 GPU 拾取缓冲。](docs/images/showcase.png)

<table>
  <tr>
    <td width="33%">
      <img src="docs/images/macos.png" alt="macOS 上的 dcc-demo：上下两个视口共享一个设备域，经 IOSurface 呈现并显示实时统计。" />
      <br /><sub><b>macOS（dcc-demo）</b>— 双视口共享 <code>WgpuDeviceDomain</code>，经 <code>IOSurface</code> 零拷贝呈现</sub>
    </td>
    <td width="33%">
      <img src="docs/images/windows.png" alt="Windows 上的 dcc-demo：上下两个视口共享一个 DX12 设备域，经 DirectComposition 共享纹理呈现并显示实时统计。" />
      <br /><sub><b>Windows（dcc-demo）</b>— 双视口共享 DX12 <code>WgpuDeviceDomain</code>，经 DirectComposition 共享纹理零拷贝呈现</sub>
    </td>
    <td width="33%">
      <img src="docs/images/web.png" alt="浏览器中的 dcc-demo：两个实时 WebGPU canvas 零拷贝呈现，并显示实时呈现统计。" />
      <br /><sub><b>Web（dcc-demo）</b>— 两个实时 WebGPU canvas，经 NSH 0.9 <code>web.host</code> 零拷贝呈现，<code>readback 0 B</code>，4× MSAA</sub>
    </td>
  </tr>
</table>

## 架构总览

![nsh-render 架构图：BYOR Renderer 与内置 Scene 两条入口共用 nsh-render-core 零拷贝桥接契约，接入 macOS CALayer、Windows DirectComposition 与 Web 宿主。](docs/images/architecture.svg)

## 接入方式一：自带渲染器（`Renderer`）

`Renderer` 负责为指定视图产出 `Frame`：Apple 平台为 `IOSurface`（`Frame::Surface`），Windows 平台为共享 D3D12 纹理（`Frame::Shared`）；Linux 的 GTK presenter 优先接受 Vulkan 导出的 DMA-BUF（`Frame::DmaBuf`），不可导出时回退 CPU 像素缓冲（`Frame::Readback`）；web 平台使用 CPU 像素缓冲（web 配置 `web.host` 时通过宿主 `<canvas>` 的 `TargetHandle::WebCanvas` 零拷贝呈现）。CPU 渲染器可通过框架提供的单次上传接口（macOS 与 iOS 使用 `nsh_render::cpu::surface`，Windows 使用 `cpu::shared`，Linux 使用 `cpu::frame`）接入，与 GPU 引擎共享同一条呈现通路。

宿主也可以反向持有渲染目标（Stage 2）：当 presenter 提供目标池时，`ViewBinding::targets` 会向渲染源交付一个 `AcquiredTarget`，源可直接渲染至 `IOSurface`、共享 D3D12 纹理、Linux DMA-BUF 平面、映射后的 CPU 像素或 web `TargetHandle::WebCanvas` 表面，并以 `TargetCompletion` 提交，而不再交付 `Frame`。Windows 目标池会按渲染源首选的呈现模式选择后备：GPU 源使用共享 D3D12 纹理，CPU 源使用预分配的 RGBA8 槽位（宿主以一次 `UpdateSubresource` 采纳）。Linux 的 `LinuxTargetPool` 为 CPU 源提供 RGBA8 `CpuPixels` 槽位，为支持 DMA-BUF 的 GPU 源提供 `TargetHandle::DmaBuf` 槽位：通过动态加载的 `libgbm.so.1` 在 DRM render node 上分配（使用显示通告的 modifier，线性回退），或在无 render node 时以线性 `/dev/udmabuf` 作为无头回退；提交接受 `TargetSync::Ready` 或 `TargetSync::SyncFd`。web 端通过 `nsh.json` 的 `web.host` 注册 `nsh-render.surface` 组件（NSH 0.9 `player.registerComponent`）：`WebTargetPool` 让 GPU 源经宿主 `<canvas>` 在共享 `GPUDevice` 上呈现（`PresentMode::WebGpuCanvas`、4× MSAA resolve、`readbackBytes` 为 0），CPU 源则以一次 `putImageData` 呈现（`PresentMode::Upload`）；未配置 `web.host` 时自动回退到 Stage 1 的 `<Image>` + PNG `Blob` URL 通路。`examples/minimal-source` 与 `examples/vello-source` 使用 CPU 槽位，`examples/vulkan-source` 则把宿主目标导入自有 Vulkan 设备（macOS 为 `IOSurface`，Windows 为共享 D3D12 纹理加时间线信号量，Linux 为 DMA-BUF 平面）；当宿主未提供目标池时，三者都会自动回退到 `Frame` 通路。`examples/dcc-demo` 在 macOS、Windows 与 web 上复用同一个统一的 `<Viewport>`。

在职责划分上，宿主负责管理视图生命周期与 presenter；渲染源（source）全权掌控图形设备、显存资源与渲染循环（除非主动选择由宿主驱动）。通过 `components!` 宏中的 `register_renderer` 完成注册：

```rust
use std::sync::Arc;
use nsh_render::{
    AttachedView, Frame, FrameClock, Renderer, PhysicalSize, RenderFrame,
    SourceCapabilities, SourceView, ViewBinding,
};

struct Vulkan; // 应用自有的渲染引擎

impl Renderer for Vulkan {
    fn capabilities(&self) -> SourceCapabilities { SourceCapabilities::default() }
    fn clock(&self) -> FrameClock { FrameClock::Pushing }
    fn attach(&self, binding: ViewBinding) -> AttachedView {
        AttachedView::new(VulkanView::retarget(binding)) // 渲染循环由引擎自行管理
    }
}

struct VulkanView;

impl SourceView for VulkanView {
    fn set_visible(&self, visible: bool) { /* 暂停渲染循环 */ }
    fn resize(&self, size: PhysicalSize) { /* 重建渲染目标 */ }
    fn shutdown(&self) { /* 停止为该视图产出帧 */ }
}

nsh_render::components!(fn register(components: &nsh_render::Components) {
    nsh_render::register_renderer(components, "app.viewport", Vulkan);
});
```

在 crate 的 `#[native_module]` 中调用宏生成的 web 入口，即可让同一份注册信息同步暴露给前端页面：

```rust
#[native_module("app/native")]
fn native(registry: &mut Registry) {
    __nsh_render_components_web(registry);
}
```

在 web 端，TSX 通过 `RenderHost` 类挂载已注册的渲染源。配置 `nsh.json` 的 `web.host` 时，页面的 `web-host.js` 提供宿主 `<canvas>`：GPU 源零拷贝呈现至该 canvas，CPU 源以一次 `putImageData` 写入；未配置时则走 Stage 1 的 `<Image>` + PNG `Blob` URL 通路。在 macOS 和 Windows 上，生成的宿主代码会将其直接绑定到原生视图。

### 渲染循环与背压控制

渲染循环运行在引擎内部，通过 `FrameOutlet` 获取租约（lease）并提交帧：

```rust
let Some(lease) = outlet.acquire() else { continue }; // 背压控制
let pixels = engine.render(size);
// CPU 引擎走框架的单次上传通道；GPU 引擎则直接提交自有的 Frame::Surface（macOS）、
// 通过自有的 TexturePool 提交 Frame::Shared（Windows），或在 Linux 提交 Frame::DmaBuf（回退 Frame::Readback）。
let frame = nsh_render::cpu::shared(size, &pixels)?; // macOS：cpu::surface；Linux：cpu::frame
outlet.deliver(lease, frame);
```

原生构建下 Apple/Windows 仅接受各自平台的零拷贝帧表示，`Frame::Readback` 仅在测试 feature `readback-frames` 下可用，无法导出的 GPU 渲染源会直接报错；Linux 上 `Frame::DmaBuf` 是 Vulkan 可导出时的首选零拷贝帧，`Frame::Readback` 是可移植 GTK presenter 的正式回退路径（GPU 源报告 `readback`，CPU 源报告 `upload`）。

### 核心机制与设计细节

- **极简契约**：仅需实现 2 个 trait 共 6 个方法（`Renderer` 3 个、`SourceView` 3 个）、2 个结构体和 1 次注册，无需手动维护序列号（serial）、代际（generation）、ID 或平台宏。`set_visible`、`resize` 和 `shutdown` 是控制产出的核心必填方法；`id`、循环控制（`set_continuous`、`set_frame_rate`、`set_scale_factor`、`set_render_scale`）及无破坏性控制钩子（`request_frame`、`reset`、`recover`）均提供安全默认实现。`examples/minimal-source` 用一个 CPU 渐变在三端完整跑通了这一流程。
- **真实引擎示例**：
  - `examples/vello-source`：使用 `vello_cpu` 在 CPU 上光栅化矢量场景。
  - `examples/vulkan-source`：构建独立的 Vulkan 设备（自建 instance、管线与离屏图像）并由独立循环推帧。macOS 上通过 `VK_EXT_metal_objects` 导入 `IOSurface`，提交由 Metal 支撑的 `Frame::Surface`；Windows 上导出为共享 D3D12 资源，配合自有 `TexturePool` 提交 `Frame::Shared`；Linux 上通过 `VK_EXT_external_memory_dma_buf` / `VK_KHR_external_memory_fd` 导出 DMA-BUF（优先使用显示通告的 DRM modifier，线性回退；设备支持时可附带显式 sync-fd）并提交 `Frame::DmaBuf`，用 `FrameOutlet::deliver_with_hooks` 的释放/呈现钩子保护已上屏槽位。各方案合成上屏时均无 CPU 拷贝，且设备所有权完全归属应用。当宿主提供 Stage 2 目标池时，它改为把宿主目标导入自有设备：macOS 为 `IOSurface`，Windows 为共享 D3D12 纹理加时间线信号量（timeline semaphore），Linux 为按 `TargetHandle::DmaBuf` 平面导入自有 Vulkan 图像显存（显式 modifier 平面布局与 release/acquire 屏障，设备支持外部信号量时提交 `TargetSync::SyncFd`，否则 `TargetSync::Ready`），并保持同样的零拷贝形态。
- **时钟模式（`FrameClock`）**：`Driven` 表示仅在宿主调用 `tick(now, interval)` 时绘制（wgpu 后端即采用此模式）；`Pushing` 表示渲染源自主运行循环，产出前先申请租约、就绪后提交，最多领先 presenter 一个缓冲池槽位（视图隐藏或尺寸为零时不会收到调度）。
- **无状态帧标识**：帧本身不携带身份信息，每次提交的身份由 outlet 自动盖章——包含视图序列号，以及通过 `FrameOutlet::set_generation` 上报的最新设备代际（仅在重建设备时上报）。渲染源无需自行编号，属于已废弃设备代的过期帧永远不会抵达 presenter。
- **独立更新与拾取通道**：通过 `AttachedView::new(view).with_updates(sink)` 可订阅视图的 props、命令与输入事件（场景词汇内部同样消费此数据流）；若仅调用 `AttachedView::new(view)`，宿主将丢弃这些事件。自带渲染器的拾取逻辑由应用自行实现，契约中的 `Pick` 与 `DrawId` 仅属于场景词汇——两套契约完全正交，`Renderer` 感知不到场景与后端类型，场景词汇也与具体设备和平台解耦。

## 接入方式二：使用场景词汇（`Scene`）

`Scene` 接收按序到达的更新流（属性、命令、动画与输入），并在每帧被询问绘制内容：清屏颜色、一个相机、一盏方向光、三角网格（单次绘制或 `Frame::draw_instanced` 实例化绘制，支持 flat 或 lambert 材质）以及线段。调用 `Frame::draw` 会返回 `DrawId`，调用 `Frame::pick`、`Frame::pick_hover`、`Frame::pick_box` 或 `Frame::pick_query`（可选按需深度、法线与 UV 缓冲）可发起异步拾取，结果随后通过 `Scene::picked` 回调返回。

```rust
use nsh_render::prelude::*;
use nsh_render::scene::Frame; // 绘制清单，而非 presenter 的上屏帧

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
        // 处理 props、命令、动画与输入事件。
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

实现 `Scene` 后，在 crate 根部通过 `components!` 宏在 macOS、Windows、Linux、iOS 与 web 上统一注册：

```rust
nsh_render::components!(fn register(components: &nsh_render::Components) {
    let mut options = RenderOptions::default();
    options.sample_count = 4; // 适配器支持时直接授予，不支持时显式降级并上报

    nsh_render::register_scene(components, "app.viewport", options, MyScene::new);
});
```

该宏会自动展开为供原生宿主调用的四个平台入口（`#[native_components(...)]`，分别对应 Linux、macOS、iOS 与 Windows），以及供 crate 的 `#[native_module]` 调用的 web 入口。应用层无需显式引用任何 `nsh-platform-*` crate，也无需额外导入（`nsh-core` 已作为 `#[native_module]` 的依赖引入）。在 web 端，`register_scene` 会将场景封装进延迟初始化的 WebGPU 运行时，一份不带 `#[cfg]` 的注册代码即可在全平台编译。

### 前端 TSX 挂载

在 TSX 侧，通过 `ts/render-component.ts` 中的 `renderComponent("app.viewport", { props, events })` 声明视口组件。它会自动合并宿主内置的 3 项属性（`paused`、`frameRate`、`renderScale`）、7 类生命周期事件（`deviceReady`、`deviceRecovered`、`overloadRecovered`、`targetChanged`、`frameStats`、`captureReady`、`error`）以及 3 项强类型宿主命令（`reset`、`recover`、`capture`）——声明直接源自 `nsh-render-core/src/protocol.rs` 并由单元测试校验，确保 Rust 与 TypeScript 永不漂移（完整用法参见 `examples/dcc-demo`；`scripts/check-apps.sh` 会对全部四个示例执行类型检查与打包）。

自带渲染器的视口同样支持无缝挂载到 web 端：只需传入 `module`（应用模块路径）并执行一次副作用导入（确保打包器保留该模块）。web 端辅助函数会自动解析模块中的 `RenderHost` 类：配置 `web.host` 时呈现至宿主 `<canvas>`，否则回退到 Stage 1 的 `<Image>` PNG 通路；在 macOS 和 Windows 上，`module` 参数与该导入语句均为空操作（no-op）。完整示例参见 `examples/minimal-source`：

```tsx
import "minimal-source/native";

const Viewport = renderComponent("app.viewport", {
  module: "minimal-source/native",
});
```

## 与其他方案的对比

![实测集成与渲染性能对比：外部 Vulkan 跨进程交帧 0.06 ms / 0 拷贝对比 egui/Qt/Slint、遮挡零渲染对比 Electron/Slint，以及 Phase 1 内置场景单绘制耗时从 8–20 µs 降至 0.1–0.2 µs。](docs/images/benchmark.svg)

我们在相同协议下使用六个技术栈绘制同一场景：本 crate、egui、Qt Quick、Slint、Tauri 与 Electron（测试装置、各栈适配器与原始运行记录见 [nsh-bench](https://github.com/aMoonkin/nsh-bench)）。真正拉开架构差距的并非单纯的帧率，而是以下两个核心问题：

### 1. 帧的所有权归属

本 crate 呈现的帧完全由应用自有的渲染器掌控——拥有独立的图形实例、渲染循环与显存，并通过 macOS `IOSurface` 或 Windows 共享 D3D12 纹理直接交付。

- **Electron** 无法直接承接这类外部帧：其画面所有权归属 Chromium 的 GPU 进程，原生渲染器只能走离屏渲染（OSR）并由应用自建合成器，且 Chromium 内部还会产生额外的画布拷贝。
- **Tauri** 缺乏离屏合成通道：原生渲染器直接绘制在底层窗口上，上方覆盖一层透明 webview。虽然两层画面能够正确叠加，但输入焦点在原生层与 web 层之间是割裂的。

### 2. 跨边界传输开销

在 macOS 上，将一个**独立进程**中的**外部 Vulkan 设备**产出的帧（即 `examples/vulkan-source` 的场景）接入 UI 合成器时，各方案的实测开销如下：

| 集成方式 | 每帧拷贝量 | 拷贝路径 | 适配层耗时（中位数） |
| --- | ---: | --- | ---: |
| `Frame::Surface` 直接作为图层内容（本 crate） | 0 | 无拷贝 | 0.06 ms |
| egui：IOSurface 经 wgpu HAL 导入为 Metal 纹理 | 0 | 无拷贝 | 0.47 ms |
| Qt Quick：IOSurface 转 CPU 图像，再经 RHI 上传 | 3.7 MB | 下行 + 上行 | 1.09 ms |
| Slint：IOSurface 转 CPU 图像，再经 GL 上传 | 3.7 MB | 下行 + 上行 | 2.56 ms |

当渲染与 UI 位于同一图形设备内时，这四者均为零拷贝，单次绘制调用的耗时差距在 3 倍以内（wgpu 系列为 146–151 ns，Slint 与 Qt 为 428–486 ns），帧一旦进入设备后的渲染成本基本对齐。**真正的分水岭在于跨设备边界的代价**：当帧来自框架外部的独立设备时，前两个方案完全免拷贝，后两个方案每帧都必须承受完整的显存回读与重新上传。

### 3. 系统级合成收益

由于帧直接作为原生系统图层（layer）呈现，位置变换、圆角裁剪、透明度与动画均由操作系统合成器直接处理，无需触发渲染器重绘。当视口被完全遮挡时，本 crate 会自动停止呈现（实测为 **0 帧**），而同条件下的 Slint 与 Electron 渲染循环仍在空转（分别产出 77 帧与 76 帧）。此外，同一组合成测试还发现 Qt 的圆角裁剪在特定层叠下实际退化为矩形，而 Tauri 的 webview 虽然能够正常对底层原生内容进行半透明着色混合，但依然存在焦点分裂问题。

### 4. 基准测试发现的瓶颈（以及 Phase 1 的修复）

在公开的六栈基准运行中，内置 `Scene` 场景词汇在单次绘制调用上耗时约 8–20 µs（直接 wgpu 系列为 146–151 ns），原因在于其每次绘制都会哈希网格并逐次绑定动态 uniform（60 Hz 下 `Pushing` 模式放 1,024 个立方体、`Driven` 模式为 56 个，同条件下 egui 为 90,109 个）。Phase 1 随后用 `Mesh::id()` 缓存、96 字节扁平 storage buffer、连续实例合批、macOS 非阻塞合并投递邮箱及完成回调直唤替换了该路径（`crates/nsh-render-wgpu/tests/bench_regression.rs` 现已验证 10,000 个同网格绘制合批为 1 次实例调用，在 macOS 上约 **0.1–0.2 µs/draw**；在 `nsh-bench` 重新跑完六栈之前，基准报告仍保留原始实测数据）。

完整的测试方法论、各栈合成能力矩阵、延迟分布及有效性威胁分析请参阅[基准测试报告](docs/design/render-integration-benchmark-results.md)；测试装置与全部运行日志保存在 [nsh-bench](https://github.com/aMoonkin/nsh-bench)。

## 平台支持详情

- **macOS**：wgpu 后端使用 Metal 渲染至复用的 `IOSurface`（支持 SDR BGRA8 或 HDR `Rgba16Float`、4× MSAA resolve 与预乘透明），经非阻塞合并邮箱交由图层 `contents` 显示。每个视图拥有独立的 `CADisplayLink`，支持可见性调度、空闲自动暂停（pause-when-clean）与帧率上限控制。无法导出为 `IOSurface` 的渲染目标会直接报错；CPU 源像素由框架单次上传（`upload`）。
- **iOS**：presenter（`crates/nsh-render-ios`）与 macOS 共享 Apple IOSurface 核心（`crates/nsh-render-apple`：Stage 2 `AppleTargetPool`、合并邮箱、CPU 上传与捕获），通过 UIKit `UIView` 的 `CALayer.contents` 呈现 `IOSurface`。`CADisplayLink` 时钟按屏幕 ProMotion 刷新率调度、空闲时暂停，并在 resign-active/后台通知到来时立即暂停并向源报告视口隐藏。直接触控、Apple Pencil 压力/倾角、捏合与指针悬停手势、间接滚轮以及硬件 `UIKey` 按键均映射到便携输入模型；crate 已在 iOS 模拟器与设备目标上交叉检查，纯输入映射逻辑可在宿主机运行单元测试。无法分配 `IOSurface` 的目标会直接报错；CPU 源经 `cpu::surface` 单次上传。
- **Windows**：wgpu 后端使用 D3D12 渲染至共享纹理（支持 SDR 或 HDR `R16G16B16A16_FLOAT` scRGB、4× MSAA resolve 与预乘透明），经 DirectComposition visual 合成并支持合成模式设备丢失有界恢复。渲染 worker 由 paint gate 时钟驱动。无法导出为共享纹理的 GPU 目标会直接报错；Stage 1 的 CPU 源像素由框架单次上传（`upload`），而 Stage 2 的 CPU 源直接写入宿主映射的 `CpuPixels` 槽位，由宿主以一次 `UpdateSubresource` 采纳（仍报告为 `upload`）。
- **Linux**：presenter（`crates/nsh-render-linux`）通过上游 `nsh-platform-linux` 使用 GTK 4。`Frame::DmaBuf` 帧在 GTK GSK renderer 与显示 `GdkDmabufFormats` 支持对应格式/modifier 时导入为 `GdkDmabufTexture`（报告 `PresentMode::DmaBuf`、`readbackBytes` 为 0，捕获按需下载纹理）；帧携带的 sync-fd 通过 `DMA_BUF_IOCTL_IMPORT_SYNC_FILE` 附加到每个平面（不可用时回退为带超时的 fd 轮询）。可移植的 RGBA8 `Frame::Readback` 帧包装为 `GdkMemoryTexture` 由视图 widget 绘制；wgpu 后端在 Linux 优先通过 Vulkan external memory 导出 DMA-BUF 目标（报告 `PresentMode::DmaBuf`、`readbackBytes` 为 0；设备支持 `VK_EXT_image_drm_format_modifier` 且显示通告 modifier 时使用分块 modifier，否则线性；设备支持外部信号量时导出显式 `SYNC_FD`），设备不支持 `VK_EXT_external_memory_dma_buf`/`VK_KHR_external_memory_fd` 时回退到 CPU 回读目标池并如实报告 `PresentMode::Readback`（CPU 源经 `nsh_render::cpu::frame` 报告 `Upload`）。格式或导入被拒绝时先协商 RGBA8/BGRA8 回退格式，再回退 CPU 回读。Stage 2 `LinuxTargetPool` 为 CPU 源提供宿主托管的 `CpuPixels` 槽位，为支持 DMA-BUF 的 GPU 源提供 `TargetHandle::DmaBuf` 槽位（通过动态加载的 `libgbm.so.1` 在 DRM render node 上分配并支持显示通告的 modifier，或无头线性 `/dev/udmabuf` 回退；接受 `TargetSync::Ready`/`TargetSync::SyncFd`）；`HostTargets` 与 `examples/vulkan-source` 将 Linux DMA-BUF 宿主目标导入自有 Vulkan 设备。GTK 帧时钟 tick 回调驱动 driven 源；可见但空闲的源会暂停该回调，并在源的 wake listener 触发时恢复。GTK 事件控制器转发指针、滚轮、按键、焦点与文本/IME 输入（`IMMulticontext` 的 commit/preedit/cancel），并支持压感笔压力/倾角与侧键以及多点触控（每个活动触点分配独立 pointer id），示例、捕获与能力矩阵沿用共享宿主规则。`examples/vulkan-source` 现已支持 Linux，既交付 `Frame::DmaBuf` 也支持 Stage 2 DMA-BUF 宿主目标导入。无头 Xvfb + lavapipe CI 覆盖 Linux 生产者、目标池、Stage 2 导入与压测/长稳套件；在真实 AMD/Intel/NVIDIA GPU 的 Wayland/X11 合成器上验证 DMA-BUF 导入与显式 sync-fd 仍是最终仅硬件可完成的检查。
- **web**：配置 `nsh.json` 的 `web.host` 后，页面通过 `nsh-render.surface`（NSH 0.9 `player.registerComponent`）创建宿主 `<canvas>`，并由浏览器 `IntersectionObserver` 驱动可见性。场景词汇随后通过 WebGPU 直接渲染至该 canvas（共享设备、4× MSAA resolve 至交换链、`PresentMode::WebGpuCanvas`、`readbackBytes` 为 0），并支持 `register_scene` 延迟初始化、`device.lost` 自动恢复与真实 WebGPU 拾取/辅助缓冲查询。CPU 源写入宿主复用的 RGBA8 缓冲，由目标池以一次 `putImageData` 呈现（`upload`）。未配置 `web.host` 时保留 Stage 1 的 `<Image>` + PNG `Blob` URL 通路。内置场景与裸 `Renderer` 均接入由 `requestAnimationFrame` 驱动的核心 presenter，`renderComponent` 通过 `RenderHost` 挂载各个视图。
- **测试后端**：`nsh-render-cpu` 软件光栅化器在无头环境下确定性地完成绘制与拾取回归测试。

输入系统覆盖指针（Hover、Enter/Leave、多键和弦、Capture、压感笔压力/倾角与多点触控）、修饰键、便携键位映射、滚轮、缩放/旋转手势、焦点、文本/IME（macOS 通过 `NSTextInputClient`，Windows 与 web 通过命令协议）以及相机 generation 标记；Linux GTK 宿主通过 GTK 事件控制器与 `IMMulticontext` 转发指针、滚轮、按键、焦点与文本/IME 输入，压感笔携带压力/倾角、触控为每个触点分配独立 pointer id。iOS 的 UIKit 宿主将直接触控与 Apple Pencil 压力/倾角（归一化到 `[-1, 1]`）映射为指针输入，并发送捏合、指针悬停、间接滚轮手势以及硬件 `UIKey` 按键事件。运行时拾取（点选、Hover、框选、按需深度/法线/UV）、`frameStats`（含 GPU timestamp 耗时与 p95 分位）、带显存预算的版本化共享资源缓存、设备丢失恢复以及零拷贝安全的 PNG 帧捕获已在 macOS、iOS、Windows、Linux 与 web 支持。

## 当前限制

- **Linux**：`Frame::DmaBuf` 契约、GTK `GdkDmabufTexture` 导入路径、wgpu 后端 Vulkan DMA-BUF 生产者（显示通告 modifier，线性回退）与显式 sync-fd 交接均已落地。`crates/nsh-render-linux` 通过 GTK 4 呈现 `Frame::Readback`（GPU 源报告 `readback`，CPU 源经 `nsh_render::cpu::frame` 报告 `upload`），在 GSK/显示能力允许时导入 `Frame::DmaBuf`（报告 `dmaBuf`、`readbackBytes` 为 0），并通过 `DMA_BUF_IOCTL_IMPORT_SYNC_FILE`（轮询回退）导入 sync-fd；Stage 2 `LinuxTargetPool` 为 CPU 源提供宿主托管的 `CpuPixels` 槽位，并为 GPU 源通过动态加载的 `libgbm.so.1` 或 `/dev/udmabuf` 提供 `TargetHandle::DmaBuf` 槽位。wgpu 后端与 `examples/vulkan-source` 在设备支持时导出 DMA-BUF 目标，前者在不支持时回退 CPU 回读；`HostTargets` 与 `examples/vulkan-source` 支持 Linux DMA-BUF 宿主目标导入。无头 Xvfb + lavapipe CI 覆盖这些路径与 Linux 压测/长稳套件；DMA-BUF 导入与显式 sync-fd 在真实 AMD/Intel/NVIDIA Linux GPU/合成器硬件上仍需验证，这是最终仅硬件可完成的检查。
- **移动端**：iOS presenter 已落地（共享 Apple IOSurface 核心、Stage 2 `AppleTargetPool`、UIKit 视图、带后台暂停的 `CADisplayLink` 时钟、触控/Pencil/手势/键盘输入），并在 iOS 模拟器与设备目标上完成交叉编译检查；真实模拟器或设备上的示例运行仍需验证。Android（`AHardwareBuffer` / `SurfaceControl`）尚未实现（规划在 Phase 4）。
- **Apple 平台与 Windows 保持严格零拷贝呈现**：macOS 与 iOS 仅接受 `Frame::Surface`（`IOSurface`），Windows 仅接受 `Frame::Shared`（共享 D3D12 纹理与 `TexturePool`）；`examples/vulkan-source` 展示两者，并在 macOS、Windows 与 Linux 上支持 Stage 2 宿主目标导入。CPU 源在 macOS / iOS 使用 `nsh_render::cpu::surface`，Windows 使用 `cpu::shared`，Linux 使用 `cpu::frame`（均报告为 `upload`），或在 Stage 2 宿主目标池下直接写入宿主映射的 `CpuPixels` 槽位（Windows 上由宿主以一次 `UpdateSubresource` 采纳）。`Frame::Readback` 是 Linux GTK 与 web 的可移植路径，在 Apple/Windows 上仅限 `readback-frames` 测试 feature 使用；不支持导出的目标会直接报错，绝不静默回读。
- **起步场景词汇边界**：内置 `Scene` 已支持 flat/Lambert 网格、实例化绘制、线段、4× MSAA、HDR、预乘透明及拾取/辅助缓冲查询，但刻意不包含纹理贴图、alpha 混合、自定义多 pass 及自定义着色器。需要完整 GPU 能力时，请使用 `register_wgpu_scene` 搭配 `WgpuScene` 逃生舱。
- **web 零拷贝已落地**：`nsh.json` 的 `web.host` 通过 NSH 0.9 `player.registerComponent` 注册 `nsh-render.surface` 组件，`WebTargetPool` 让 GPU 源经 `TargetHandle::WebCanvas` 在共享 `GPUDevice` 上零拷贝呈现（`readbackBytes` 为 0、4× MSAA），CPU 源则以一次 `putImageData` 呈现。未配置 `web.host` 时自动回退到 Stage 1 的 `<Image>` + PNG `Blob` URL 通路；每个 `WebSceneRuntime` 仍持有独立的 WebGPU 设备域。
- **Windows 合成视口可见性与多屏独立 DPI（已通过上游 `longbridge/nsh#7852`/`#7853`/`#7854` 闭环）**：窗口隐藏或最小化时，上游 `release_surface` 会向合成视口派发一次 `placed(None)`，由 `WindowsHost` 通知源视图暂停并在 `ComposedPresenter::hide` 重置缓存以便恢复；`ts/render-component.ts` 会在 Windows 侧自动透传响应式的 `currentWindow().state()?.scaleFactor ?? pixelRatio()`（`displayScale` / `nsh_render_windows::DISPLAY_SCALE_PROP`），多屏次窗口与嵌入式 `AppView` 均可获得精确的逐窗口 DPI（未传递该 prop 的纯 Rust 宿主仍保留 `window_scale()` 回退；`NSH_RENDER_NO_COMPOSE` 非合成路径则继续使用 Direct2D `GetDpi` 与 domain 级绘制门控）。详见 [docs/design/upstream-nsh-windows.md](docs/design/upstream-nsh-windows.md)。
- **跨栈基准测试范围**：公开的六栈对比采集自每平台一台测试机且测于 Phase 1 提速之前（详见[报告](docs/design/render-integration-benchmark-results.md)）；Phase 1 的绘制提交预算由 `crates/nsh-render-wgpu/tests/bench_regression.rs` 在 CI 中守护。

## 运行示例

本工作区依赖 `vendor/nsh` 子模块与 Rust `stable` 工具链（MSRV `1.98`，edition 2024）。若 `nsh` 已在 `PATH` 中，可直接运行：

```sh
nsh run examples/dcc-demo
```

或通过仓库内置的 CLI 源码运行：

```sh
cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

Windows 平台命令相同。在示例窗口中：左键拖拽或 `Alt + 拖拽` 旋转视角，中键拖拽平移，滚轮或触控板捏合缩放，点击立方体可选中物体；右侧面板支持重置相机、暂停自动旋转以及切换 `Lambert` / `Flat` 着色模式。

### 运行 web 示例

```sh
AR_wasm32_unknown_unknown="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/bin/llvm-ar" \
CC_wasm32_unknown_unknown=clang \
  nsh run --target web examples/dcc-demo
```

**环境依赖**：需安装 `wasm32-unknown-unknown` 编译目标、`llvm-tools` rustup 组件（上述 `llvm-ar` 所在位置），以及与内置 CLI 版本严格匹配的 `wasm-bindgen-cli`（当前为 `0.2.129`）。

> **提示**：WebGPU 仅在安全上下文（secure context，即 `localhost` / `127.0.0.1` 或 HTTPS）下可用，局域网 IP 无法直接启用。若需从其他机器访问开发服务器，请先通过 SSH 隧道将远端端口转发至本地回环地址：
>
> ```sh
> ssh -N -L 18791:127.0.0.1:8791 user@host
> ```
>
> 随后在浏览器打开 `http://127.0.0.1:18791/`。

## 验证与测试

```sh
scripts/verify.sh          # 运行完整的本地 27 步验证矩阵
scripts/verify.sh --quick  # 仅运行格式检查、clippy、单元测试与文档构建
scripts/check-apps.sh      # 使用 nsh 检查并打包全部四个示例应用
```

完整的 `verify.sh` 包含 27 个步骤：代码格式化与 clippy（`-D warnings`）、workspace 单元测试与文档生成（含空目标文档检查）、demo 宿主检查、应用打包检查、facade feature 矩阵编译、Windows、wasm 与 iOS 交叉编译检查（缺少 Xcode SDK 或目标时会自动跳过）、独立 web host 检查，以及 crate 依赖方向 / 零词汇泄漏 / 可移除渲染器 / 应用禁带 `readback-frames` 守卫。`cargo test --workspace` 覆盖多视口、resize 风暴、device-loss 风暴、Rust↔TS 协议一致性与吞吐回归套件，各步骤详细日志输出在 `target/verify/` 目录下。

`check-apps.sh` 会依次在 `$NSH`、`PATH` 和 `vendor/nsh/target/debug/` 中查找 NSH CLI 并对全部四个示例（`dcc-demo`、`minimal-source`、`vello-source`、`vulkan-source`）执行类型检查与打包；若均未找到则自动跳过（避免触发完整 CLI 重编）。

### 无头渲染、一致性与压测回归

以下命令无需图形窗口即可运行：

```sh
cargo test -p nsh-render-cpu --test golden              # 软件光栅化后端与基准图像比对
cargo test -p nsh-render-wgpu --test neutral_parity     # 验证 wgpu 与软件后端渲染结果一致
cargo test -p nsh-render-wgpu --test pick_parity        # 点选、Hover、框选、深度/法线/UV 拾取一致性
cargo test -p nsh-render-wgpu --test line_pick_parity   # CPU / 1x wgpu / 4x MSAA 线段遮挡拾取一致性
cargo test -p nsh-render-wgpu --test msaa_pick          # 4x MSAA 渲染与辅助拾取通道
cargo test -p nsh-render-wgpu --test bench_regression   # 1,000 / 10,000 draws 合批与 CPU 预算回归
cargo test -p nsh-render-wgpu --test soak -- --ignored  # 可选多视口长稳测试
cargo test -p nsh-render-wgpu --test linux_dmabuf_stress -- --ignored  # 可选 Linux DMA-BUF 扩展长稳测试
cargo test -p nsh-render-linux --lib targets::tests    # Linux 目标池并发 resize 压测
```

当有意修改渲染行为后，可通过环境变量更新基准图：

```sh
NSH_RENDER_CPU_UPDATE_GOLDEN=1 cargo test -p nsh-render-cpu --test golden
```

### 端到端冒烟测试与诊断开关

以下脚本会拉起真实渲染管线；macOS 与 Windows 脚本需在已解锁的图形桌面会话中运行：

```sh
scripts/smoke-macos.sh    # 在临时 .app 中启动 demo，截图保存至 target/verify/smoke-macos.png
scripts/smoke-windows.ps1 # 在 Windows 上启动 demo，截图保存至 target/verify/smoke-windows.png
scripts/smoke-linux.sh    # 启动 demo 的 Linux 宿主（无显示时走 Xvfb），截图保存至 target/verify/smoke-linux.png
scripts/smoke-web.sh      # 通过 CDP 驱动无头 Chrome 运行，截图保存至 target/verify/smoke-web.png
```

*注：若 macOS 处于锁屏状态，`smoke-macos.sh` 将以退出码 `2` 终止。*

`smoke-windows.ps1` 会在首次运行时构建 demo 的 Windows 宿主、启动 dev server，并带上 `NSH_RENDER_CAPTURE` 启动宿主；通过 SSH（session 0）运行时，它会用临时 `schtasks /IT` 任务在交互式桌面会话中启动宿主并在结束后删除该任务。若没有可用的交互式桌面会话，则以退出码 `2` 终止。

`scripts/smoke-linux.sh [dcc-demo|minimal-source|vello-source|vulkan-source]` 会在首次运行时构建示例的 Linux 宿主、启动 dev server，并在无 `DISPLAY`/`WAYLAND_DISPLAY` 时通过 `xvfb-run -a` 启动宿主并带上 `NSH_RENDER_CAPTURE` 等待 PNG；当 `nsh` CLI 或显示/Xvfb 不可用时以退出码 `2` 终止。若机器没有 `/dev/dri/renderD*` GPU 节点，脚本会自动为 `dcc-demo` 设置 `NSH_RENDER_ALLOW_SOFTWARE=1`（其他示例可通过 `SMOKE_ALLOW_SOFTWARE=1` 显式启用）。

`smoke-web.sh` 针对的是 `dcc-demo`；若需单独验证裸渲染源路径，可运行 `nsh package --target web examples/minimal-source` 构建 web 运行时——打包页面通过示例自带的 `web-host.js` canvas 呈现，仅在未配置 `web.host` 时回退到 `<Image>`（打包产物仅保留静态导入引用的模块，因此应用需对 UI 模块执行一次副作用导入）。

捕获真实 Metal 管线与 AppKit 合成画面：

```sh
NSH_RENDER_CAPTURE="$PWD/target/dcc-demo.png" \
  cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

默认在第 8 个提交帧后写出截图，可通过 `NSH_RENDER_CAPTURE_AFTER=<serial>` 调整捕获时机。此外，框架提供四个诊断环境变量用于模拟异常与调试：

```sh
NSH_RENDER_FORCE_DEVICE_LOST=30 nsh run -v examples/dcc-demo       # 在第 30 帧后强制触发设备丢失
NSH_RENDER_FORCE_SETUP_FAILURE=2 nsh run -v examples/dcc-demo      # 模拟前 2 次恢复重试失败
NSH_RENDER_FORCE_HIDDEN=180,destroy nsh run -v examples/dcc-demo   # macOS：每 360 个 tick 中隐藏 180 个 tick
NSH_RENDER_PICK_AT=0.5,0.45 nsh run -v examples/dcc-demo           # 输出指定归一化坐标处的 CPU 拾取日志
```

### 持续集成（CI）

每次提交 pull request 或推送至 `main` 分支时，GitHub Actions 均在 GitHub 官方托管 runner 上自动执行各平台验证矩阵：

- **Linux（`ubuntu-latest`）**：安装 GTK 4 与图形开发包，并运行 `xvfb-run -a scripts/verify.sh --quick --portable`（格式化、clippy、含 `nsh-render-linux` 的可移植单元测试、文档、facade feature 矩阵与架构边界守卫），随后在 Xvfb + lavapipe 下以 `--test-threads=1` 运行 `nsh-render-wgpu`、`dcc-demo` 与 `vulkan-source` 套件（包含快速 Linux DMA-BUF 压测回归测试）。
- **Windows（`windows-latest`）**：运行全量 Windows 原生 crate 测试（含 `nsh-render-windows` 共享纹理与 CPU 目标池、`nsh-render-wgpu --features readback-frames`）及 `--all-targets` 编译检查。
- **macOS（`macos-15`）**：运行 `scripts/verify.sh --quick --portable`（含全量 macOS clippy、文档与守卫）、iOS 模拟器/设备交叉检查（clippy、测试 clippy、`readback-frames` feature 检查与文档；平台测试在宿主机任务中运行），以及 `cargo test -p nsh-render-apple -p nsh-render-macos`（`IOSurface` 目标池、CPU/捕获核心与 presenter 单元测试）；涉及真实 Metal 硬件设备的完整 GPU 测试与 `soak` 长稳套件在本地物理机上通过 `scripts/verify.sh` 与 `cargo test -p nsh-render-wgpu --test soak -- --ignored` 执行。

## 仓库结构

| 模块路径 | 职责说明 |
| --- | --- |
| `crates/nsh-render` | 门面（facade）crate：重导出核心契约，组装后端与平台绑定（`components!`、`register_scene`、`register_wgpu_scene`、`register_renderer`） |
| `crates/nsh-render-core` | 桥接契约层：定义 renderer 与 presenter 接口、更新流、输入事件（含文本/IME）、性能统计、线协议（wire protocol）与 TS 声明生成器 |
| `crates/nsh-render-runtime` | 托管运行时契约：提供 `Runtime`、`RuntimeSource`、渲染选项及回读辅助 |
| `crates/nsh-render-scene` | 基础场景词汇：定义 `Scene`、`Frame`（单次/实例化绘制、拾取与辅助通道查询）与 `SelectionCoordinator` |
| `crates/nsh-render-wgpu` | wgpu 渲染后端：包含设备域、版本化资源缓存、GPU profiler、渲染 worker、目标池（MSAA/HDR）、presenter、拾取与设备恢复机制 |
| `crates/nsh-render-scene-wgpu` | 场景词汇的 wgpu 录制器（storage buffer 实例合批、MSAA、按需 ID/辅助目标），由原生 worker 与 web 运行时共用 |
| `crates/nsh-render-cpu` | CPU 软件光栅化后端（颜色、ID、深度/法线/UV 拾取）及其基准图回归测试 |
| `crates/nsh-render-component` | 平台无关的宿主规则：处理属性同步、捕获、事件转发、多键和弦/多点触控指针适配与便携键位映射（原生与 web 共用） |
| `crates/nsh-render-linux` | Linux 平台实现：GTK 4 原生组件、`GdkMemoryTexture` 回读与 `GdkDmabufTexture` DMA-BUF presenter（显式 sync-fd 导入）、帧时钟 tick 回调、GTK 输入控制器、捕获、`cpu::frame` 辅助与 Stage 2 `LinuxTargetPool`（`CpuPixels` 及经 `libgbm.so.1`/`/dev/udmabuf` 分配的 DMA-BUF 槽位） |
| `crates/nsh-render-apple` | Apple 平台共享核心（macOS + iOS）：IOSurface 布局、Stage 2 `AppleTargetPool`、非阻塞合并邮箱、`cpu::surface` 上传与 IOSurface PNG 捕获 |
| `crates/nsh-render-macos` | macOS 平台实现：原生视图、AppKit 输入/IME/触控、空闲暂停 `CADisplayLink` 时钟与捕获（基于 `nsh-render-apple`） |
| `crates/nsh-render-ios` | iOS 平台实现：UIKit 视图、触控/Pencil/手势/键盘输入、带后台暂停的 `CADisplayLink` 时钟与图层树捕获（基于 `nsh-render-apple`） |
| `crates/nsh-render-windows` | Windows 平台实现：DirectComposition 与绘制 presenter、Stage 2 目标池（共享 D3D12 与 CPU 像素）、合成模式设备恢复、D3D11 staging 捕获与时钟线程 |
| `crates/nsh-render-web` | web 宿主实现：presenter、`Components` 源注册表、`RenderHost` 类与 `WebTargetPool`（零拷贝 WebGPU canvas + CPU `putImageData`）；开启 `renderer` feature 后包含延迟 WebGPU `WebSceneRuntime`、`device.lost` 恢复与 WebGPU 拾取 |
| `examples/dcc-demo` | 完整交互示例：包含 TSX 工作区与 `native/` 下的 Rust 渲染 crate |
| `examples/minimal-source` | 最小跨平台桥接示例：单个视口搭配 `Driven` 模式的 CPU 渐变源，支持 macOS、iOS、Windows、Linux 与 web |
| `examples/vello-source` | 自带 CPU 矢量渲染器示例（基于 `vello_cpu`） |
| `examples/vulkan-source` | 自带 Vulkan 引擎示例，零拷贝交付 IOSurface（macOS）、共享 D3D12 纹理（Windows）与 DMA-BUF（Linux，优先使用显示通告的 DRM modifier 并线性回退，设备支持时附带显式 sync-fd）帧，并支持 Stage 2 宿主目标导入 |
| `ts/render-component.ts` | 跨应用共享的视口协议声明（与 `protocol.rs` 自动校验一致）与 web 挂载辅助模块 |

## 延伸文档

- [架构设计（docs/architecture.md）](docs/architecture.md)：深入解析 crate 边界划分、renderer 契约、场景词汇设计、GPU 生命周期管理、线协议与验证矩阵。
- [开发路线图（docs/roadmap.md）](docs/roadmap.md)：战略方向（短期补强内置 DCC 底座、长期做强 BYOR 零拷贝宿主）与分阶段进度。
- [Phase 1 实施计划（docs/design/phase-1-plan.md）](docs/design/phase-1-plan.md)：已完成的 Phase 1（v0.2）工作包实施规格。
- [Stage 2 目标移交设计（docs/design/target-handoff.md）](docs/design/target-handoff.md)：Phase 2 宿主托管渲染目标架构设计。
- [Web 零拷贝设计（docs/design/web-canvas.md）](docs/design/web-canvas.md)：Web 零拷贝呈现架构（Route C，已通过 NSH 0.9 `web.host` + Stage 2 目标落地）。
- [上游 nsh Windows 适配记录与补丁规格（docs/design/upstream-nsh-windows.md）](docs/design/upstream-nsh-windows.md)：记录已合入 `longbridge/nsh` 的 `#7852`/`#7853`/`#7854` 闭环方案及历史 RFC/补丁规格。
- [基准测试报告（docs/design/render-integration-benchmark-results.md）](docs/design/render-integration-benchmark-results.md)：六栈集成基准测试结果与方法（[计划](docs/design/render-integration-benchmark.md)）。
- [交互示例（examples/dcc-demo）](examples/dcc-demo)：查看完整的双视口 3D 场景与 UI 联动实现。
