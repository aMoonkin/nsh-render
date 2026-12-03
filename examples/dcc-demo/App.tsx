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
  type ViewRef,
  windowSize,
} from "nsh";
import { Button as BaseButton } from "nsh/base";
import { renderComponent } from "../../ts/render-component";
import { WebHost, type WebFrame } from "dcc-demo/native";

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

/** A viewport presented through `<Image>`: the Rust `WebHost` class wraps
 * the scene in a render runtime and hands it to `nsh-render-web`'s
 * presenter, which drives its clock on `requestAnimationFrame` and pushes
 * each frame here as a `Blob` URL over its PNG bytes — the host side of the
 * frame-source interface, exactly as the native hosts drive their viewports.
 * The
 * view's `<img>` keeps displaying the last decoded frame until the next
 * one has decoded, so presentation never blanks between frames. Frames
 * render on demand: every animation frame while the turntable runs, else
 * when input, layout or prop changes make the scene dirty. */
function WebViewportView(props: WebViewportViewProps) {
  const viewport = new WebHost();
  const frame = signal("");
  let frameUrl: string | undefined;
  const size = signal({ width: 0, height: 0 });
  let imageRef: ViewRef | undefined;
  let drag: [number, number] | undefined;
  let pinch = 0;

  props.api?.({
    resetCamera: () => viewport.resetCamera(),
  });

  effect(() => {
    viewport.setTurntable(props.turntable());
  });
  effect(() => {
    viewport.setShading(props.shading());
  });
  effect(() => {
    const { width, height } = size();
    const scale = Math.min(pixelRatio(), 1.5, 1280 / Math.max(width, height));
    viewport.resize(width, height, scale);
  });

  // The element's intersection with the page: `measure` gives the view's
  // rect in the root view, `windowSize` the page it is clipped by. The
  // realm has no IntersectionObserver, so visibility is polled here and on
  // window resizes.
  const reportIntersection = () => {
    const ref = imageRef;
    if (!ref) {
      viewport.setIntersecting(false);
      return;
    }
    const win = windowSize();
    ref
      .measure()
      .then((m) => {
        if (!m) {
          viewport.setIntersecting(false);
          return;
        }
        const x = m.pagePosition.x;
        const y = m.pagePosition.y;
        const { width, height } = m.bounds.size;
        viewport.setIntersecting(
          width > 0 && height > 0 && x < win.width && y < win.height &&
            x + width > 0 && y + height > 0,
        );
      })
      .catch(() => viewport.setIntersecting(false));
  };
  effect(() => {
    // Subscribing to `windowSize` re-reports the intersection on resizes.
    windowSize();
    reportIntersection();
  });

  const pan = PanResponder.create({
    onStartShouldSetPanResponder: () => props.interactive === true,
    onPanResponderGrant: () => {
      drag = undefined;
      pinch = 0;
      viewport.pointer("down", 0, 0, "left");
    },
    onPanResponderMove: (e, g) => {
      if (e.touches.length >= 2) {
        const a = e.touches[0];
        const b = e.touches[1];
        const d = Math.hypot(a.pageX - b.pageX, a.pageY - b.pageY);
        if (pinch > 0 && d > 0) {
          viewport.scroll(Math.log(d / pinch) / 0.012);
        }
        pinch = d;
        drag = undefined;
        return;
      }
      pinch = 0;
      const move: [number, number] = [g.dx, g.dy];
      if (drag) {
        viewport.pointer("move", move[0] - drag[0], move[1] - drag[1], "left");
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
      }
      heldAt = undefined;
      return;
    }
    if (held !== pressed) {
      held = pressed;
      heldAt = position;
      viewport.pointer("down", 0, 0, pressed);
      return;
    }
    const dx = position.x - (heldAt?.x ?? position.x);
    const dy = position.y - (heldAt?.y ?? position.y);
    heldAt = position;
    viewport.pointer("move", dx, dy, pressed);
  };

  // The presenter pushes frames; register the callbacks, then start the
  // device. Frames and errors arrive until the view is disposed.
  let alive = true;
  viewport.onFrame((rendered) => {
    if (!alive) return;
    const url = URL.createObjectURL(
      new Blob([new Uint8Array(rendered.png)], { type: "image/png" }),
    );
    if (frameUrl) URL.revokeObjectURL(frameUrl);
    frameUrl = url;
    frame.set(url);
    props.onFrame?.(rendered);
  });
  viewport.onError((message) => {
    if (alive) props.onError?.(message);
  });
  viewport
    .start()
    .catch((error: unknown) => {
      if (alive) props.onError?.(error instanceof Error ? error.message : String(error));
    });
  cleanup(() => {
    alive = false;
    viewport.dispose();
    if (frameUrl) URL.revokeObjectURL(frameUrl);
    frameUrl = undefined;
  });

  return (
    <Image
      ref={(node) => {
        imageRef = node;
        reportIntersection();
      }}
      {...pan.panHandlers}
      onMouseMove={(e) => dragButton(e.pressedButton, e.position)}
      onMouseUp={(e) => {
        if (!e.button || held !== e.button) return;
        viewport.pointer("up", 0, 0, e.button);
        held = undefined;
        heldAt = undefined;
      }}
      onWheel={(e) => {
        if (props.interactive !== true) return;
        // As the platform's own wheel zoom scales deltas: a line is about
        // 33 points, precise deltas are points already.
        viewport.scroll(e.delta.y * (e.deltaMode === "lines" ? 33 : 1));
      }}
      onLayout={(e) => {
        size.set(e.bounds.size);
        reportIntersection();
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
                        : presentMode === "readback"
                          ? "CPU readback"
                          : presentMode;
                  presentation.set(mode);
                  presenter.set(
                    `Present · ${mode} · ${targetWidth}×${targetHeight} · gen ${generation}`,
                  );
                  const gpu = gpuMs > 0 ? ` · gpu ${gpuMs.toFixed(2)} ms` : "";
                  const readback =
                    readbackBytes > 0
                      ? ` · readback ${(readbackBytes / 1_000_000).toFixed(1)} MB`
                      : "";
                  pool.set(
                    `Slots ${poolSlots} (${poolInFlight} in flight) · present ${presentMs.toFixed(1)} ms (max ${presentMsMax.toFixed(1)}) · encode ${encodeMs.toFixed(1)} ms${gpu} · update ${updateMs.toFixed(1)} ms${readback}`,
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
          {web
            ? "App.tsx · native/hosts/web.rs · WebGPU · PNG · Image"
            : `App.tsx · native/scene.rs · Shared device domain · ${presentation()}`}
        </Text>
      </View>
    </View>
  );
}

mount(App);
