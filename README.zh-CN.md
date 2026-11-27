[English](README.md) | [简体中文](README.zh-CN.md)

# nsh-render

为 [Native Shell](vendor/nsh) 应用提供的原生渲染视口：用与后端无关的 `Scene` 词汇描述一帧、
让 NSH 负责渲染；或者自带渲染器，通过 `FrameSource` 接缝把帧交给 NSH。无论哪种方式，原生组件、
渲染 worker、目标池、输入传输和呈现都由 NSH 负责。

## 状态：早期

- 所有 crate 都是 `0.1.0`，从未发布过；应用通过 path 依赖本仓库。Rust API 与 TSX wire 协议
  会不经通知地变更——没有任何兼容性承诺。
- macOS 是真正被使用的平台：开发和完整验证矩阵都在那里运行。Windows 在每次完整 verify 中做
  交叉检查，并在另一台机器上手动验证。web presenter 是一个 MVP。
- 在基于此构建之前，请先读[已知缺口与风险](#已知缺口与风险)。

## 两种用法

| 你手上是… | 实现 | 注册 |
|---|---|---|
| 没有渲染器，或者想用框架自带的 | `Scene`：一帧画什么 | `register_component` |
| 自带渲染器（Vulkan、Metal、自研引擎） | `FrameSource`：帧从哪里来 | `register_source` |

两种都只需要一个依赖（`nsh-render`），以及在应用的 `#[native_components(...)]` 函数里一次
注册调用，平台是 macOS 和 Windows。两个契约互不相交：`FrameSource` 里不会出现场景、draw id
或任何后端类型；场景词汇里也不会出现设备、交换链或平台。

### 简单模式：描述一个场景

`Scene` 描述一帧要画什么——清屏色、一个相机、一盏方向光、带 flat 或 lambert 材质的三角网格、
线段——由框架负责渲染（原生平台上是 wgpu，测试里是软件光栅器）。拾取也是词汇的一部分：
`Frame::draw` 返回网格的 `DrawId`，`frame.pick(request_id, position)` 记录一次拾取，答案经
`Scene::picked` 带回。

```rust
use nsh_render::prelude::*;
use nsh_render::scene::Frame; // 绘制列表，不是 presenter 的帧

const IDENTITY: [[f32; 4]; 4] =
    [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];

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

impl SceneEvents for MyScene {} // 这个场景不产生业务事件
```

```rust
let mut options = RenderOptions::default();
options.sample_count = 4; // 是一个请求：后端可以授予更少
nsh_render::register_component(components, "app.viewport", options, MyScene::new);
```

TSX 侧用 `nativeComponent("app.viewport")` 声明视口。`examples/dcc-demo` 从头到尾就是这个
模式。

### 自带渲染器

`FrameSource` 为每个视图产出 `nsh_render::Frame`：任何平台都可以是 CPU 像素，Apple 平台上是
IOSurface，Windows 上是共享 D3D12 纹理。宿主拥有视图和 presenter；源拥有设备、资源，以及
（除非它选择被驱动）自己的循环。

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
nsh_render::register_source(components, "app.viewport", MyEngine);
```

- `FrameClock::Driven` 表示由 NSH 驱动你（`tick(now, interval)`），内置的 wgpu 后端就是这样；
  `Pushing` 表示平台只报告可见/隐藏、尺寸和缩放，你的循环有帧就交。
- lease 就是背压：pushing 源最多只能领先 presenter 三个池槽位；隐藏或零尺寸的视图不会收到
  任何工作。
- 裸的 frame source 不会收到业务更新或输入（`updates: None`），也没有拾取；那些属于场景层。
- 能力、lease 和释放规则就是契约，细节见 [docs/architecture.md](docs/architecture.md) 的
  “Frame sources” 一节。

## 目前可用的部分

| 方面 | 状态 |
|---|---|
| 后端 | wgpu（Metal、D3D12、WebGPU）和一个确定性的软件光栅器；两者绘制同一套中性场景词汇 |
| macOS presenter | Metal 直接渲染进保留的 IOSurface，作为 `CALayer.contents` 显示——没有逐帧 CPU 拷贝；异步 RGBA8 回读是回退路径 |
| Windows presenter | D3D12 共享纹理经 DirectComposition visual 上屏——没有 CPU 拷贝；CPU 回读是回退路径 |
| Web presenter | 离屏 WebGPU 渲染一帧，回读成 PNG data URL，经 `<Image>` 显示 |
| 帧时钟 | macOS（14+）上逐视图 display link，带可见性调度和帧率上限；Windows 上是 domain 级 paint-gate 时钟线程 |
| 输入 | macOS 上鼠标键、修饰键、ANSI 键盘（不含文字输入）与触控板 pinch；Windows 上指针与滚轮 |
| 拾取 | `Frame::pick` 由两种后端各自的按需 id pass 回答；web host 使用 CPU 射线兜底 |
| 恢复 | 设备丢失、帧完成失败或 `setup`/`render` 失败都会带退避地重启 worker；应用先看到 `error`，随后是 `deviceReady` 和 `deviceRecovered` |
| 统计 | `frameStats` 事件：帧计数、各跳过原因、当前生效的 presenter 模式、目标与池占用、每秒耗时 |
| 捕获 | `NSH_RENDER_CAPTURE` 把一个已呈现帧写成 PNG（macOS 和 Windows） |
| 测试 | 软件后端黄金图、双后端渲染与拾取一致性、frame-source 接缝测试、队列与协议单元测试 |

## 已知缺口与风险

- **没有 Linux presenter。** `FrameKinds::DMA_BUF` 已在契约中声明，但没有任何 `Frame` 变体
  携带它，也没有东西呈现它。
- **没有移动端。** iOS 和 Android 尚未开始。
- **frame-source 接缝只有一个真实实现。** 内置 wgpu 后端经由 `RuntimeSource` 跨越它；其余
  实现都是测试夹具。还没有任何外部 Vulkan、Metal 或自研引擎真正接入过。
- **裸 `FrameSource` 收不到输入、业务更新，也没有拾取。** 那些属于场景层，是这一版本有意
  排除的。
- **中性词汇有意保持很小。** 没有 MSAA（请求 4× 会被授予 1× 并作为降级上报）、没有纹理、
  没有透明或混合、没有多 pass 渲染，也没有自定义 shader。逃生通道是用自定义 `WgpuScene` 调
  `register_wgpu`。
- **没有 CI。** 所有检查都是本地脚本（`scripts/verify.sh` 和两个 smoke 脚本）；push 时不会
  运行任何东西。
- **没有性能基线。** 没有发布任何数字；请在你自己的负载上测量。
- **Windows 验证是手动的**，而且那台 Windows 机器不总是在手边。两条 presenter 路径是靠
  构造验证的、不是靠运行；composed 视口在设备丢失后还不会重建自己的设备；可见性是 domain
  级 paint gate——一个正在绘制的 domain 里被遮挡的视口仍会渲染。
- **web presenter 是一个 MVP。** 每个视口各持有一个 WebGPU device，每一帧都以 PNG data
  URL 跨过去，并且必须有 WebGPU 和安全上下文。

## 试一试

工作区使用 `vendor/nsh` submodule 及其固定的 Rust 1.98.1 toolchain。若 `nsh` CLI 在
PATH 上：

```sh
nsh run examples/dcc-demo
```

或直接通过 vendor 里的 CLI：

```sh
cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

同一条命令在 Windows 上运行示例。在视口里拖拽（或 Alt+拖拽）orbit，中键拖拽 pan，滚轮或
触控板 pinch 缩放，点击 cube 选中它；面板可以重置相机、暂停 turntable、切换 Lambert / flat 着色。

### Web

```sh
AR_wasm32_unknown_unknown="$HOME/.rustup/toolchains/1.98.1-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/bin/llvm-ar" \
CC_wasm32_unknown_unknown=clang \
  nsh run --target web examples/dcc-demo
```

前置条件：`wasm32-unknown-unknown` rust target、`llvm-tools` rustup component（提供上面用到
的 `llvm-ar`），以及与 vendored CLI 记录的版本匹配的 `wasm-bindgen-cli`（当前是
`cargo install wasm-bindgen-cli --version 0.2.129`）。该命令构建 web 运行时、启动开发服务器
并打印应用地址；用支持 WebGPU 的浏览器打开它。

WebGPU 需要安全上下文：回环地址是安全上下文，机器的 LAN 地址不是。从另一台机器访问时，
要么在 dev server 前面放一个 HTTPS 端点，要么用 SSH 隧道转发到它的回环端口：

```sh
ssh -N -L 18791:127.0.0.1:8791 user@host
```

然后打开 `http://127.0.0.1:18791/`。

### 验证

```sh
scripts/verify.sh          # 完整本地验证；任何一步失败就以非零退出
scripts/verify.sh --quick  # 仅宿主机：fmt、clippy、测试、文档
```

`verify.sh` 依次运行格式化、`-D warnings` 的 clippy、workspace 测试、文档构建、demo host
检查、门面特性矩阵、Windows/wasm 交叉检查以及依赖方向检查；每一步的日志在
`target/verify/`。渲染测试不需要窗口：

```sh
cargo test -p nsh-render-cpu --test golden            # 软件后端对比提交在仓库里的黄金图
cargo test -p nsh-render-wgpu --test neutral_parity   # 同一场景在 wgpu 与软件后端上渲染，像素一致
cargo test -p nsh-render-wgpu --test pick_parity      # 同样的拾取，同样的答案（macOS）
```

只有在有意的渲染变更之后才重新生成黄金图：
`NSH_RENDER_CPU_UPDATE_GOLDEN=1 cargo test -p nsh-render-cpu --test golden`。

两个 smoke 脚本运行真实环境（都需要未锁屏的 GUI 会话）：

```sh
scripts/smoke-macos.sh   # 把 demo 包进临时 .app 启动，截图写入 target/verify/smoke-macos.png；锁屏时 SKIP（退出码 2）
scripts/smoke-web.sh     # headless Chrome 经 CDP 等待真实帧出现，保存 target/verify/smoke-web.png
```

要自己捕获真实的 wgpu/Metal 管线和 AppKit 合成：

```sh
mkdir -p "$PWD/target"
NSH_RENDER_CAPTURE="$PWD/target/dcc-demo.png" cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

截图会在第 8 个已呈现帧之后写出（`NSH_RENDER_CAPTURE_AFTER=<serial>` 可以推迟它）。四个诊断
开关在真实运行中验证恢复、可见性和拾取（默认都关闭）：

```sh
NSH_RENDER_FORCE_DEVICE_LOST=30 nsh run -v examples/dcc-demo     # 第 30 帧后销毁设备；观察 deviceRecovered
NSH_RENDER_FORCE_SETUP_FAILURE=2 nsh run -v examples/dcc-demo    # 让第一次恢复重试的 setup 失败一次
NSH_RENDER_FORCE_HIDDEN=180,destroy nsh run -v examples/dcc-demo # 仅 macOS：每 180 个 tick 隐藏 180 个 tick；`,destroy` 还会在首次隐藏时销毁设备
NSH_RENDER_PICK_AT=0.5,0.45 nsh run -v examples/dcc-demo         # 在某个位置运行场景的 CPU 射线拾取并打出 id
```

## 各部分在哪里

| Crate | 角色 |
|---|---|
| `crates/nsh-render` | 应用依赖的门面：重导出契约，并把后端与平台配对（`register_component`、`register_wgpu`、`register_source`） |
| `crates/nsh-render-core` | 与后端无关的契约：场景词汇、frame-source 与 presenter 接缝、选项、输入、统计与 wire 协议 |
| `crates/nsh-render-wgpu` | wgpu 后端：device domain、场景 worker、目标池、presenter、拾取与恢复 |
| `crates/nsh-render-scene-wgpu` | 在 wgpu 上记录中性绘制词汇；由 native worker 和 web presenter 共用 |
| `crates/nsh-render-cpu` | 确定性的软件后端及其黄金图测试 |
| `crates/nsh-render-component` | 与平台无关的 host 规则：props、捕获、事件转发、指针适配器与 pre-spawn 队列 |
| `crates/nsh-render-macos` | macOS 原生组件：视图、presenter 的显示侧、display-link 时钟与输入 |
| `crates/nsh-render-windows` | Windows 原生组件：共享纹理与回读 presenter、DirectComposition 与时钟线程 |
| `crates/nsh-render-web` | WebGPU 离屏 presenter（PNG data URL） |
| `examples/dcc-demo` | 示例应用：TSX 工作区加 `native/` Rust crate |

## 文档

- [docs/architecture.md](docs/architecture.md)——crate 与模块边界、frame-source 契约、场景
  词汇、GPU 生命周期规则、wire 协议与验证矩阵。
- [docs/roadmap.md](docs/roadmap.md)——从当前切片到可靠渲染组件的工程计划，含逐项状态。
- [examples/dcc-demo](examples/dcc-demo)——简单模式的完整示例。
