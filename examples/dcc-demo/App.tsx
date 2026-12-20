import {
  type NativeComponentRef,
  mount,
  platform,
  signal,
  Text,
  View,
} from "nsh";
import { Button as BaseButton } from "nsh/base";
import { renderComponent } from "../../ts/render-component";

type Shading = "material" | "normals";

type ViewportProps = {
  turntable?: boolean;
  shading?: Shading;
};

type ViewportEvents = {
  selectionChanged: { ids: string[] };
  cameraChange: { yaw: number; pitch: number; distance: number };
};

/** The viewport component; its scene is native/src/scene.rs. The host's props
 * and events (`paused`, `frameRate`, `deviceReady`, `frameStats`, ...) come
 * from the helper, which `ts/render-component.ts` writes once. */
const Viewport = renderComponent<ViewportProps, ViewportEvents>("dcc.viewport", {
  props: ["turntable", "shading"],
  events: ["selectionChanged", "cameraChange"],
  module: "dcc-demo/native",
});

/** The web runtime presents the same scene through a host-owned `<canvas>`:
 * the page's `web-host.js` registers it and `nsh-render-web` drives it, so
 * Web, macOS and Windows mount one `<Viewport>` with one set of handlers. */
const web = platform.os === "web";
const windows = platform.os === "windows";

/** What every pointer payload carries: where it happened in the view. */
type PointerPlace = { position: { x: number; y: number } };

/** The modifier keys, as every pointer payload reports them. */
type PointerModifiers = {
  shift: boolean;
  control: boolean;
  alt: boolean;
  platform: boolean;
};

function Button(props: { title: string; onPress: () => void }) {
  return (
    <BaseButton
      onPress={props.onPress}
      style={{
        height: 36,
        justifyContent: "center",
        alignItems: "center",
        borderRadius: 6,
        borderWidth: 1,
        borderColor: "#344256",
        backgroundColor: "#202939",
      }}
      activeStyle={{ backgroundColor: "#2b374b" }}
    >
      <Text style={{ color: "#d8e1ee", fontSize: 12 }}>{props.title}</Text>
    </BaseButton>
  );
}

function SectionTitle(props: { children: string }) {
  return (
    <Text style={{ color: "#64748b", fontSize: 11, fontWeight: "bold" }}>
      {props.children}
    </Text>
  );
}

function App() {
  const turntable = signal(true);
  const shading = signal<Shading>("material");
  const camera = signal(
    web
      ? "Orbit: drag · Zoom: wheel / pinch"
      : "Orbit: Alt+drag · Pan: middle drag · Zoom: wheel / pinch",
  );
  const selection = signal("Nothing selected");
  const frames = signal("GPU starting…");
  const target = signal("Target · negotiating…");
  const presenter = signal("Present · waiting…");
  // What presents the viewport: the footer names it, and only the granted
  // backend can say it (a readback fallback is not a WebGPU canvas).
  const presentation = signal("—");
  const backend = signal("—");
  const pool = signal("Slots · waiting…");
  let viewport: NativeComponentRef | undefined;
  let second: NativeComponentRef | undefined;

  // NSH's Windows host gives a native component no pointer events (the
  // component's hit test leaves them to the view), so this side forwards the
  // mouse as `pointer` commands and the presenter turns them into the
  // scene's input protocol, deltas included. macOS keeps its native input
  // path.
  const forwardPointer = (
    target: NativeComponentRef | undefined,
    phase: "down" | "move" | "up" | "cancel",
    position: { x: number; y: number },
    button: string | null,
    pressed: string | null,
    modifiers: PointerModifiers,
  ) => {
    if (!windows || !target) return;
    target.command("pointer", {
      phase,
      x: position.x,
      y: position.y,
      button,
      pressed,
      modifiers,
    });
  };

  // One set of handlers per viewport. They read their ref when the
  // event fires: it is assigned after the first render.
  const pointerDown = (target: () => NativeComponentRef | undefined) =>
    (e: PointerPlace & { modifiers: PointerModifiers }) =>
      forwardPointer(target(), "down", e.position, "left", null, e.modifiers);
  const pointerMove = (target: () => NativeComponentRef | undefined) =>
    (e: PointerPlace & { pressedButton: string | null; modifiers: PointerModifiers }) =>
      forwardPointer(target(), "move", e.position, null, e.pressedButton, e.modifiers);
  const pointerUp = (target: () => NativeComponentRef | undefined) =>
    (e: PointerPlace & { button: string | null; modifiers: PointerModifiers }) =>
      forwardPointer(target(), "up", e.position, e.button, null, e.modifiers);
  const pointerLeave = (target: () => NativeComponentRef | undefined) =>
    (e: PointerPlace & { modifiers: PointerModifiers }) =>
      forwardPointer(target(), "cancel", e.position, null, null, e.modifiers);

  return (
    <View style={{ flex: 1, flexDirection: "column", backgroundColor: "#11151d" }}>
      <View
        style={{
          height: 58,
          flexDirection: "row",
          alignItems: "center",
          justifyContent: "space-between",
          paddingHorizontal: 20,
          borderBottomWidth: 1,
          borderColor: "#273142",
        }}
      >
        <View style={{ flexDirection: "row", alignItems: "center", gap: 12 }}>
          <Text style={{ color: "#f39a54", fontSize: 20, fontWeight: "bold" }}>NSH</Text>
          <Text style={{ color: "#94a3b8", fontSize: 12 }}>DCC VIEWPORT</Text>
        </View>
        <Text style={{ color: "#64748b", fontSize: 12 }}>
          {`TSX UI · Rust wgpu · ${backend()}`}
        </Text>
      </View>

      <View style={{ flex: 1, flexDirection: "row" }}>
        <View style={{ flex: 1, flexDirection: "column" }}>
          <View
            style={{ flex: 1 }}
            onPressDown={pointerDown(() => viewport)}
            onMouseMove={pointerMove(() => viewport)}
            onMouseUp={pointerUp(() => viewport)}
            onMouseLeave={pointerLeave(() => viewport)}
          >
            <Viewport
              ref={(node) => (viewport = node)}
              turntable={turntable()}
              paused={!turntable()}
              shading={shading()}
              onDeviceReady={({ domainId, backend: granted, generation }) => {
                backend.set(granted.toUpperCase());
                // `targetChanged` fires only when a preference is downgraded;
                // reaching `deviceReady` without one means the requested 4×
                // sRGB target was granted as asked.
                if (target() === "Target · negotiating…") {
                  target.set("Target · sRGB · MSAA 4×");
                }
                console.log(
                  `viewport attached to shared device domain ${domainId} (${granted}, generation ${generation})`,
                );
              }}
              onDeviceRecovered={({ generation, attempts, cause }) => {
                console.log(
                  `viewport recovered on device generation ${generation} after ${attempts} attempt(s), cause ${cause}`,
                );
              }}
              onOverloadRecovered={({ dropped }) => {
                console.log(`overload recovered: ${dropped} updates dropped`);
                // Which state to resend after an overload — or whether to
                // call reset — is the application's own policy; this demo
                // leaves the scene as it is.
              }}
              onTargetChanged={({ requested, granted, reasons }) => {
                for (const reason of reasons) {
                  console.log(`target preference downgraded: ${reason}`);
                }
                const format =
                  granted.format === "bgra8"
                    ? "BGRA8"
                    : granted.format === "rgba8"
                      ? "RGBA8"
                      : "RGBA16F";
                const colorSpace = granted.colorSpace === "srgb" ? "sRGB" : granted.colorSpace;
                const suffix =
                  requested.sampleCount === granted.sampleCount
                    ? ""
                    : ` (requested ${requested.sampleCount}×)`;
                target.set(
                  `Target · ${colorSpace} ${format} · MSAA ${granted.sampleCount}×${suffix}`,
                );
              }}
              onSelectionChanged={({ ids }) => {
                selection.set(
                  ids.length ? `Selected · ${ids.join(", ")}` : "Nothing selected",
                );
              }}
              onCameraChange={({ yaw, pitch, distance }) => {
                camera.set(
                  `Camera · yaw ${yaw.toFixed(2)} · pitch ${pitch.toFixed(2)} · d ${distance.toFixed(1)}`,
                );
              }}
              onFrameStats={({
                submitted,
                displayed,
                effectiveRate,
                tickInterval,
                presentMode,
                generation,
                targetWidth,
                targetHeight,
                poolSlots,
                poolInFlight,
                readbackBytes,
                presentMs,
                presentMsMax,
                encodeMs,
                gpuMs,
                updateMs,
              }) => {
                frames.set(
                  `GPU · ${displayed} presented / ${submitted} submitted · ${effectiveRate.toFixed(1)} fps · tick ${(tickInterval * 1000).toFixed(2)} ms`,
                );
                const mode =
                  presentMode === "iosurface"
                    ? "IOSurface"
                    : presentMode === "sharedTexture"
                      ? "Shared texture"
                      : presentMode === "dmaBuf"
                        ? "DMA-BUF"
                        : presentMode === "webgpuCanvas"
                          ? "WebGPU canvas"
                          : presentMode === "upload"
                            ? web
                              ? "2D canvas upload"
                              : "CPU upload"
                            : presentMode === "readback"
                              ? "CPU readback"
                              : presentMode;
                presentation.set(mode);
                presenter.set(
                  `Present · ${mode} · ${targetWidth}×${targetHeight} · gen ${generation}`,
                );
                const gpu = gpuMs > 0 ? ` · gpu ${gpuMs.toFixed(2)} ms` : "";
                // A zero-copy canvas reports no presentation copy at all; a
                // CPU canvas pays exactly one upload.
                const readback =
                  readbackBytes > 0
                    ? `readback ${(readbackBytes / 1_000_000).toFixed(1)} MB`
                    : "readback 0 B";
                pool.set(
                  `Slots ${poolSlots} (${poolInFlight} in flight) · present ${presentMs.toFixed(1)} ms (max ${presentMsMax.toFixed(1)}) · encode ${encodeMs.toFixed(1)} ms${gpu} · update ${updateMs.toFixed(1)} ms · ${readback}`,
                );
              }}
              onError={({ message }) => frames.set(`Render error · ${message}`)}
              style={{ flex: 1 }}
            />
          </View>
          <View
            style={{ flex: 1 }}
            onPressDown={pointerDown(() => second)}
            onMouseMove={pointerMove(() => second)}
            onMouseUp={pointerUp(() => second)}
            onMouseLeave={pointerLeave(() => second)}
          >
            <Viewport
                ref={(node) => (second = node)}
                turntable={false}
                paused
                shading="normals"
                frameRate={30}
                onDeviceReady={({ domainId, backend, generation }) => {
                  console.log(
                    `second viewport attached to shared device domain ${domainId} (${backend}, generation ${generation})`,
                  );
                }}
                onDeviceRecovered={({ generation, attempts, cause }) => {
                  console.log(
                    `second viewport recovered on device generation ${generation} after ${attempts} attempt(s), cause ${cause}`,
                  );
                }}
                style={{ flex: 1 }}
              />
          </View>
        </View>

        <View
          style={{
            width: 276,
            padding: 18,
            gap: 18,
            borderLeftWidth: 1,
            borderColor: "#273142",
            backgroundColor: "#171d28",
          }}
        >
          <SectionTitle>SCENE</SectionTitle>
          <View style={{ gap: 6 }}>
            <Text style={{ color: "#e2e8f0", fontSize: 16, fontWeight: "600" }}>Cube</Text>
            <Text style={{ color: "#7d8ba1", fontSize: 12 }}>Mesh · Lambert material</Text>
            <Text style={{ color: "#f39a54", fontSize: 12 }}>{selection()}</Text>
          </View>

          <View style={{ gap: 8 }}>
            <SectionTitle>DISPLAY</SectionTitle>
            <Button
              title="Reset camera"
              onPress={() => viewport?.command("resetCamera", {})}
            />
            <Button
              title={turntable() ? "Pause turntable" : "Resume turntable"}
              onPress={() => turntable.set(!turntable())}
            />
            <Button
              title={shading() === "normals" ? "Material colors" : "Flat shading"}
              onPress={() =>
                shading.set(shading() === "normals" ? "material" : "normals")
              }
            />
          </View>

          <View style={{ gap: 6 }}>
            <SectionTitle>STATUS</SectionTitle>
            <Text style={{ color: "#94a3b8", fontSize: 11 }}>{camera()}</Text>
            <Text style={{ color: "#94a3b8", fontSize: 11 }}>{frames()}</Text>
            <Text style={{ color: "#94a3b8", fontSize: 11 }}>{target()}</Text>
            <Text style={{ color: "#94a3b8", fontSize: 11 }}>{presenter()}</Text>
            <Text style={{ color: "#94a3b8", fontSize: 11 }}>{pool()}</Text>
          </View>
        </View>
      </View>

      <View
        style={{
          height: 30,
          flexDirection: "row",
          alignItems: "center",
          paddingHorizontal: 14,
          borderTopWidth: 1,
          borderColor: "#273142",
        }}
      >
        <Text style={{ color: "#64748b", fontSize: 11 }}>
          {`App.tsx · native/scene.rs · Shared device domain · ${presentation()}`}
        </Text>
      </View>
    </View>
  );
}

mount(App);
