import {
  type Accessor,
  Image,
  type NativeComponentRef,
  cleanup,
  effect,
  mount,
  nativeComponent,
  PanResponder,
  pixelRatio,
  platform,
  signal,
  Text,
  View,
} from "nsh";
import { Button as BaseButton } from "nsh/base";
import { WebHost, type WebFrame } from "dcc-demo/native";

type Shading = "material" | "normals";

type ViewportProps = {
  turntable?: boolean;
  paused?: boolean;
  shading?: Shading;
  /** This viewport's frame-rate cap; without it the domain's fallback applies. */
  frameRate?: number;
};

type ViewportEvents = {
  deviceReady: {
    domainId: number;
    backend: string;
    adapter: string;
    generation: number;
    /** The Windows adapter LUID the device landed on, when known. */
    adapterLuid?: { high: number; low: number };
    /** Whether frames reach the screen without a CPU copy. */
    zeroCopy?: boolean;
  };
  deviceRecovered: { generation: number; attempts: number; cause: string };
  overloadRecovered: { dropped: number };
  targetChanged: {
    requested: { colorSpace: string; alpha: string; sampleCount: number };
    granted: {
      format: string;
      colorSpace: string;
      alpha: string;
      sampleCount: number;
      maxSize: number;
      copySource: boolean;
    };
    reasons: string[];
  };
  selectionChanged: { ids: string[] };
  cameraChange: { yaw: number; pitch: number; distance: number };
  frameStats: {
    submitted: number;
    displayed: number;
    coalesced: number;
    ticks: number;
    rendered: number;
    skippedInvisible: number;
    skippedCapped: number;
    skippedBusy: number;
    tickTimestamp: number;
    tickInterval: number;
    effectiveRate: number;
    presentMode: "iosurface" | "sharedTexture" | "dmaBuf" | "readback";
    generation: number;
    targetWidth: number;
    targetHeight: number;
    targetBytes: number;
    poolSlots: number;
    poolInFlight: number;
    readbackBytes: number;
    updateMs: number;
    updateMsMax: number;
    encodeMs: number;
    encodeMsMax: number;
    presentMs: number;
    presentMsMax: number;
    slotCycleMs: number;
    slotCycleMsMax: number;
  };
  error: { code: string; message: string };
};

/** The wgpu scene implemented in native/src/hosts/native.rs. */
const Viewport = nativeComponent<ViewportProps, ViewportEvents>("dcc.viewport", {
  props: ["turntable", "paused", "shading", "frameRate"],
  events: [
    "deviceReady",
    "deviceRecovered",
    "overloadRecovered",
    "targetChanged",
    "selectionChanged",
    "cameraChange",
    "frameStats",
    "error",
  ],
});

/** The web runtime has no native components: the same scene renders in
 * native/src/hosts/web.rs and presents through an <Image>. */
const web = platform.os === "web";
const windows = platform.os === "windows";

type WebViewportApi = { resetCamera: () => void };

/** What every pointer payload carries: where it happened in the view. */
type PointerPlace = { position: { x: number; y: number } };

/** The modifier keys, as every pointer payload reports them. */
type PointerModifiers = {
  shift: boolean;
  control: boolean;
  alt: boolean;
  platform: boolean;
};

type WebViewportViewProps = {
  turntable: Accessor<boolean>;
  shading: Accessor<Shading>;
  interactive?: boolean;
  api?: (api: WebViewportApi) => void;
  onFrame?: (frame: WebFrame) => void;
  onError?: (message: string) => void;
};

/** A viewport presented through `<Image>`: the Rust `WebHost` class
 * renders one offscreen WebGPU frame per animation frame and answers it as
 * a PNG the image view shows. The view's `<img>` keeps displaying the last
 * decoded frame until the next one has decoded, so presentation never
 * blanks between frames. Frames render on demand: every animation frame
 * while the turntable runs, else when input, layout or prop changes make
 * the scene dirty. */
function WebViewportView(props: WebViewportViewProps) {
  const viewport = new WebHost();
  const frame = signal("");
  const size = signal({ width: 0, height: 0 });
  let dirty = true;
  let drag: [number, number] | undefined;
  let pinch = 0;

  props.api?.({
    resetCamera: () => {
      viewport.resetCamera();
      dirty = true;
    },
  });

  effect(() => {
    viewport.setTurntable(props.turntable());
    dirty = true;
  });
  effect(() => {
    viewport.setShading(props.shading());
    dirty = true;
  });

  const pan = PanResponder.create({
    onStartShouldSetPanResponder: () => props.interactive === true,
    onPanResponderGrant: () => {
      drag = undefined;
      pinch = 0;
      viewport.pointer("down", 0, 0, "left");
      dirty = true;
    },
    onPanResponderMove: (e, g) => {
      if (e.touches.length >= 2) {
        const a = e.touches[0];
        const b = e.touches[1];
        const d = Math.hypot(a.pageX - b.pageX, a.pageY - b.pageY);
        if (pinch > 0 && d > 0) {
          viewport.scroll(Math.log(d / pinch) / 0.012);
          dirty = true;
        }
        pinch = d;
        drag = undefined;
        return;
      }
      pinch = 0;
      const move: [number, number] = [g.dx, g.dy];
      if (drag) {
        viewport.pointer("move", move[0] - drag[0], move[1] - drag[1], "left");
        dirty = true;
      }
      drag = move;
    },
    onPanResponderRelease: () => viewport.pointer("up", 0, 0, "left"),
    onPanResponderTerminate: () => viewport.pointer("up", 0, 0, "left"),
  });

  // The pan responder owns the primary button (orbit and pinch). The
  // middle and right buttons pan, as the desktop hosts report them, and
  // the web host reports no press for those either: this starts the drag
  // on its first move and keeps the button held and the last position
  // for the deltas.
  let held: string | undefined;
  let heldAt: { x: number; y: number } | undefined;
  const dragButton = (
    pressed: string | null,
    position: { x: number; y: number },
  ) => {
    if (props.interactive !== true) return;
    if (!pressed || pressed === "left") {
      if (held) {
        viewport.pointer("up", 0, 0, held);
        held = undefined;
        dirty = true;
      }
      heldAt = undefined;
      return;
    }
    if (held !== pressed) {
      held = pressed;
      heldAt = position;
      viewport.pointer("down", 0, 0, pressed);
      dirty = true;
      return;
    }
    const dx = position.x - (heldAt?.x ?? position.x);
    const dy = position.y - (heldAt?.y ?? position.y);
    heldAt = position;
    viewport.pointer("move", dx, dy, pressed);
    dirty = true;
  };

  let alive = true;
  let busy = false;
  const tick = (time: number) => {
    if (!alive) return;
    requestAnimationFrame(tick);
    const { width, height } = size();
    if (busy || width < 2 || height < 2 || (!dirty && !props.turntable())) return;
    dirty = false;
    busy = true;
    const scale = Math.min(pixelRatio(), 1.5, 1280 / Math.max(width, height));
    viewport
      .render(Math.round(width * scale), Math.round(height * scale), time)
      .then((rendered) => {
        busy = false;
        if (!alive) return;
        frame.set(rendered.png);
        props.onFrame?.(rendered);
      })
      .catch((error: unknown) => {
        busy = false;
        if (alive) props.onError?.(error instanceof Error ? error.message : String(error));
      });
  };
  requestAnimationFrame(tick);
  cleanup(() => {
    alive = false;
    viewport.dispose();
  });

  return (
    <Image
      {...pan.panHandlers}
      onMouseMove={(e) => dragButton(e.pressedButton, e.position)}
      onMouseUp={(e) => {
        if (!e.button || held !== e.button) return;
        viewport.pointer("up", 0, 0, e.button);
        held = undefined;
        heldAt = undefined;
        dirty = true;
      }}
      onWheel={(e) => {
        if (props.interactive !== true) return;
        // As the platform's own wheel zoom scales deltas: a line is about
        // 33 points, precise deltas are points already.
        viewport.scroll(e.delta.y * (e.deltaMode === "lines" ? 33 : 1));
        dirty = true;
      }}
      onLayout={(e) => {
        size.set(e.bounds.size);
        dirty = true;
      }}
      src={frame()}
      style={{
        flex: 1,
        backgroundColor: "#05070b",
        // The frame's pixels have the box's aspect: covering fills the box
        // without cropping.
        objectFit: "cover",
      }}
    />
  );
}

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
  const frames = signal(web ? "WebGPU starting…" : "GPU starting…");
  // The web path has no native component and no negotiation: its host owns
  // an RGBA8 offscreen target and `targetChanged` never fires.
  const target = signal(web ? "Target · sRGB RGBA8 (web)" : "Target · negotiating…");
  const presenter = signal(web ? "Present · WebGPU canvas" : "Present · waiting…");
  // What presents the viewport: the footer names it, and only the granted
  // backend can say it (a readback fallback on a native host is not an
  // IOSurface).
  const presentation = signal(web ? "WebGPU canvas" : "—");
  const backend = signal(web ? "WebGPU" : "—");
  const pool = signal(web ? "Slots · browser-managed" : "Slots · waiting…");
  let viewport: NativeComponentRef | undefined;
  let second: NativeComponentRef | undefined;
  let webViewport: WebViewportApi | undefined;
  let frameCount = 0;
  let fpsWindowStart = 0;
  let fps = 0;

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

  const onWebFrame = (rendered: WebFrame) => {
    camera.set(
      `Camera · yaw ${rendered.yaw.toFixed(2)} · pitch ${rendered.pitch.toFixed(2)} · d ${rendered.distance.toFixed(1)}`,
    );
    selection.set(rendered.selected ? "Selected · cube" : "Nothing selected");
    if (rendered.serial === 1) {
      console.log(`web viewport rendering on ${rendered.backend}`);
    }
    const now = performance.now();
    frameCount += 1;
    if (fpsWindowStart === 0) fpsWindowStart = now;
    const elapsed = now - fpsWindowStart;
    if (elapsed >= 1000) {
      fps = (frameCount * 1000) / elapsed;
      frameCount = 0;
      fpsWindowStart = now;
    }
    frames.set(
      `Web · ${rendered.serial} frames · ${rendered.width}×${rendered.height} · ${fps.toFixed(0)} fps`,
    );
  };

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
          {web ? (
            <WebViewportView
              turntable={turntable}
              shading={shading}
              interactive
              api={(api) => (webViewport = api)}
              onFrame={onWebFrame}
              onError={(message) => frames.set(`Render error · ${message}`)}
            />
          ) : (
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
                  const format = granted.format
                    .replace("Bgra8Unorm", "BGRA8")
                    .replace("Rgba8Unorm", "RGBA8");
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
                        : presentMode === "readback"
                          ? "CPU readback"
                          : presentMode;
                  presentation.set(mode);
                  presenter.set(
                    `Present · ${mode} · ${targetWidth}×${targetHeight} · gen ${generation}`,
                  );
                  const readback =
                    readbackBytes > 0
                      ? ` · readback ${(readbackBytes / 1_000_000).toFixed(1)} MB`
                      : "";
                  pool.set(
                    `Slots ${poolSlots} (${poolInFlight} in flight) · present ${presentMs.toFixed(1)} ms (max ${presentMsMax.toFixed(1)}) · encode ${encodeMs.toFixed(1)} ms · update ${updateMs.toFixed(1)} ms${readback}`,
                  );
                }}
                onError={({ message }) => frames.set(`Render error · ${message}`)}
                style={{ flex: 1 }}
              />
            </View>
          )}
          {web ? (
            <WebViewportView turntable={() => false} shading={() => "normals"} interactive />
          ) : (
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
          )}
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
              onPress={() => {
                if (web) {
                  webViewport?.resetCamera();
                } else {
                  viewport?.command("resetCamera", {});
                }
              }}
            />
            <Button
              title={turntable() ? "Pause turntable" : "Resume turntable"}
              onPress={() => turntable.set(!turntable())}
            />
            <Button
              title={shading() === "normals" ? "Material colors" : "Normal colors"}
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
          {web
            ? "App.tsx · native/hosts/web.rs · WebGPU · PNG · Image"
            : `App.tsx · native/hosts/native.rs · Shared device domain · ${presentation()}`}
        </Text>
      </View>
    </View>
  );
}

mount(App);
