# DCC demo 重构记录

本文记录 `examples/dcc-demo/native` 这次重构的结论，作为后续把同类整理推广到整个
`nsh-render` 的参考。原则优先于具体文件名；示例以当前实现为准。

日期：2026-11-25

## 1. 目标

- 让场景（Scene）和宿主（Host）的职责边界在名字和目录上都能直接看出来。
- 把协议字符串、shader、GPU 资源和测试从主逻辑里分离出来。
- 用类型和显式状态机替代散落的 bool/字符串，减少“靠注释才能读懂”的状态。
- 保持行为不变，并在 native 与 wasm 两个 target 上验证。

## 2. 最终结构

```
examples/dcc-demo/native/src/
  lib.rs                     # 只做注册
  protocol.rs                # TSX 与场景共享的协议名
  scene.rs                   # Scene / SceneGpu / ViewSettings / 指针状态机
  scene/tests.rs             # 场景私有单元测试
  hosts.rs                   # 导出 NativeHost / WebHost
  hosts/native.rs            # native 平台的 WgpuScene 驱动
  hosts/native/tests.rs      # headless worker / readback 测试
  hosts/web.rs               # web 运行时的 WebHost class
  shaders/scene.wgsl         # 场景 shader
```

关键类型：

- `Scene`：相机、视图设置、输入语义、picking 请求和 render pass。
- `SceneGpu`：某设备代际的 GPU 资源（共享 pipeline、bind group、uniform、depth、id）。
- `ViewSettings { shading: Shading, turntable: bool }`：场景侧的视图/播放参数。
- `Shading { Material, Normals }`：模式选择，不再用 `normal_colors: bool`。
- `PointerGesture { Idle, PressPending, Orbit, Pan }`：指针交互状态。
- `NativeHost`：实现 `WgpuScene`，负责 native worker 的生命周期、dt、readback 和诊断。
- `WebHost`：web runtime 的 class，负责逐帧渲染和占位 selection。

## 3. 本次改动清单

1. **场景与宿主分层**
   - `DccSceneCore` → `Scene`；native 适配器 → `NativeHost`；web 适配器 → `WebHost`。
   - `lib.rs` 只负责注册，不再混入场景逻辑。
   - native 专属的 `FrameClock`、`PickAtProbe`、`NSH_RENDER_PICK_AT` 移到
     `hosts/native.rs`；web 的占位 selection 移到 `hosts/web.rs`。

2. **GPU 资源分组**
   - `SceneGpu` 收拢 `shared`、`bind_group`、`uniform`、`depth`、`id`。
   - `Scene { gpu: Option<SceneGpu> }`；`attach` 创建，`detach` 丢弃。
   - CPU 状态（相机、视图设置、picking 记账）跨设备代际保留。

3. **状态类型化**
   - `normal_colors: bool` → `Shading` enum，在 `apply` 的协议边界解析。
   - `shading` 和 `turntable` 收进 `ViewSettings`。
   - `paused`、`frameRate` 留在 host：它们控制出帧调度，不是场景行为。

4. **协议与常量**
   - `protocol.rs` 集中 component、props、commands、events、payload 字段、
     shading 值、web 输入字符串和 cube 的 selection id。
   - WGSL 移到 `shaders/scene.wgsl`，用 `include_str!`。
   - `SHARED_RESOURCE_KEY` 放在资源归属处，`PICK_AT_ENV` 留在诊断处。
   - 不抽 wgpu debug label、log/错误消息和 TSX 字面量。

5. **指针状态机**
   - 用 `PointerGesture` 替代并列的 `gesture`/`click` 字段。
   - `press_binding` 统一“按钮 + 修饰键 → 交互”的绑定。
   - `Camera::press/drag/release/cancel` 负责迁移；`Scene::on_pointer_*` 按 phase 分派。
   - `CLICK_DRAG_THRESHOLD` 命名，行为保持不变。

6. **测试与模块布局**
   - 私有单测放 `scene/tests.rs`、`hosts/native/tests.rs`，用 `#[cfg(test)] mod tests;`。
   - 顶层 `tests/` 只用于公开 API 的 integration tests。
   - 使用 Rust 2018+ 的 `foo.rs + foo/bar.rs` 布局，不使用 `mod.rs`。

## 4. 可复用的经验

1. **先定职责轴，再命名和分文件**
   不要从 `Core`、`Adapter`、`Viewport` 这类容器词出发。先问：这是场景内容、运行时
   驱动，还是框架基础设施？

2. **名字要说明角色，不说明容器**
   `Scene`、`SceneGpu`、`ViewSettings`、`NativeHost`、`WebHost` 比
   `DccSceneCore`、`NativeViewport` 更直接。一个 Host 不是 Viewport，一个 Scene
   也不该叫 Core。

3. **Scene 与 Host 的边界只有一条**
   Scene 决定“场景是什么、怎么响应输入、录什么 pass”；Host 决定“设备生命周期、
   何时出帧、最终 target、readback、present”。状态放在消费它的那一侧。

4. **协议字符串只在边界出现一次**
   组件名、prop/command/event 名、payload 字段集中定义；进入内部立刻解析成类型，
   不在内部继续传裸字符串。

5. **用类型表达状态**
   - 模式选择 → enum
   - 真正的二态 → bool（如 `turntable`）
   - 可选数值 → `Option<T>`（如 `frameRate`）
   - 一次性动作 → command（如 `resetCamera`）
   - 相关状态 → 收进 `ViewSettings` 这类结构

6. **状态机优于并列字段 + 嵌套 match**
   用一个 enum 表达完整状态，迁移放在小方法里，绑定规则做成纯函数；避免两个字段
   可能互相矛盾。

7. **GPU 资源按生命周期分组**
   Scene 持有自己的 pass 资源（uniform、bind group、depth、id）；Host 持有最终
   color target、encoder、readback。`attach/detach` 围绕设备代际，CPU 状态不受影响。

8. **平台差异隔离在 Host**
   诊断探针、占位 selection、readback 能力都属于宿主；共享 Scene 不应出现宿主策略
   的 `cfg` 分支。

9. **测试跟着可见性走**
   需要私有访问的测试放模块旁的 `tests.rs`；走公开 API 的才放顶层 `tests/`。
   不要为了移动测试扩大公开 API，也不要用 `#[path]` 把私有单测塞进顶层 `tests/`。

10. **术语先对齐再落地**
    `native` 在 NSH 里至少有两种含义：Rust/native module（web 也编译）和 native
    平台（相对 web）。文档和命名必须明确是哪一种；平台路径该叫 desktop 就叫
    desktop。

11. **小步、可验证地重构**
    每类改动后保持行为不变，跑完整验证矩阵；跨平台 crate 至少 native + wasm 两个
    target 都 check。

## 5. 推广到 nsh-render 的 playbook

按阶段推进，不要一次性铺开：

1. **画职责图**
   对 `crates/nsh-render`、`nsh-render-wgpu`、`nsh-render-macos/windows/web` 和
   examples 标出：框架公开类型、scene 侧 API、host/worker/presenter 内部、协议/事件名。
   找出“同一概念两个名字”和“一个类型承担两个职责”的地方。

2. **命名审计**
   搜索 `*Core`、`*Adapter`、`*Viewport`、重复的 `*Scene`。内部类型按角色改名；
   公开 API 先加别名或废弃路径，不做破坏性重命名。

3. **协议集中**
   把跨 crate 重复出现的 contract 字符串收口（如 `deviceReady`、`targetChanged`、
   `deviceRecovered`、`overloadRecovered`）。只集中有共享语义的名字，保留 wgpu
   label、日志、错误文案的就地可读性。

4. **状态类型化**
   检查 scene 实现里的裸 bool/字符串：模式选择用 enum，可选值用 `Option`，宿主
   调度参数不要下移到 scene；把相关视图参数收进 `*Settings`。

5. **交互状态机**
   检查 gesture、drag、selection 这类多阶段状态；用状态 enum + 迁移方法替代并列
   字段和嵌套 match，绑定规则独立成函数。

6. **GPU 所有权审计**
   scene 只持有自己的 pass 资源；worker/host 持有 target pool、readback、presenter。
   按设备代际提供 attach/detach 或等价生命周期接口，不把 target/readback 细节
   泄漏进 scene。

7. **测试布局迁移**
   优先处理测试量大的模块：把 `#[cfg(test)] mod tests` 拆到 `<module>/tests.rs`；
   公开 API 的 integration tests 留在 `tests/`。这一步是机械改动，单独 PR，不要和
   架构改动混在一起。

8. **文档同步**
   README、roadmap、示例里的路径和命名跟上；把 dcc-demo 当作参考实现。

## 6. 反例与护栏

- 不要把 GPU pass 资源搬到 Host：那会让 Host 知道 depth/id 格式、uniform 布局和
  picking 语义，native/web 两边还得各实现一遍。
- 不要为真正二态的 bool 强造 enum（如 `turntable`）；也不要为模式选择保留 bool
  （如 `normal_colors`）。
- 不要抽所有字符串：debug label、log/错误消息、TSX 字面量留在原地。
- 不要为了测试扩大公开 API，也不要用 `#[path]` 把私有单测塞进顶层 `tests/`。
- 不要把 Host 叫成 Viewport；不要把 `native` 当成桌面平台的唯一含义。
- 不要把 demo 特有的抽象硬塞进框架；只推广真正跨场景的边界。
- 不破坏已发布的公开签名；内部重命名和公开兼容分开处理。
- 一次 PR 解决一类问题，避免“重构 + 行为变化 + 格式化”混在一起。

## 7. 验证

当前 demo 的验证命令：

```sh
cargo check -p nsh-dcc-demo-native
cargo check -p nsh-dcc-demo-native --target wasm32-unknown-unknown
cargo clippy -p nsh-dcc-demo-native --all-targets
cargo fmt -p nsh-dcc-demo-native -- --check
cargo test -p nsh-dcc-demo-native
```

当前结果：10 个测试通过。

注意：`examples/dcc-demo/.nsh/types` 是 `nsh` 生成的本地缓存。修改 Rust 侧导出的
class/成员后，需要跑一次 `nsh`（或 `nsh check`）重新生成；它不随 Cargo 测试更新。

## 8. PR checklist

- [ ] Scene 不包含设备生命周期、target、readback、环境变量或宿主策略。
- [ ] Host 不解释业务 prop，只做协议转发、运行时集成和呈现。
- [ ] 协议字符串集中在协议模块，内部使用类型化状态。
- [ ] 模式选择是 enum；bool 只用于真正的二态；宿主调度参数没有下移。
- [ ] 多阶段交互使用显式状态机，没有并列字段互相竞争。
- [ ] GPU pass 资源按生命周期分组，attach/detach 与设备代际对应。
- [ ] 私有单测在 `<module>/tests.rs`，顶层 `tests/` 只测公开 API。
- [ ] 模块使用非 `mod.rs` 布局。
- [ ] native 和 wasm 都 check；clippy、fmt、test 全通过。
- [ ] README/roadmap/示例路径同步；`.nsh/types` 由 `nsh` 重新生成。
