/**
 * The protocol every render viewport shares, and the component helper that
 * adds it to an application's own props and events.
 *
 * The host reads `paused`, `frameRate` and `renderScale` from every viewport
 * it registers and raises the seven events below; `nativeComponent` wants
 * each name declared, so without this module every application repeats them.
 * Declare only what you own and pass it to `renderComponent`.
 *
 * On the web the same call mounts the same source through the app's UI set:
 * pass `module`, the set's specifier, and import it once for its side effect
 * so a packaged build keeps it.
 */

import {
  type Bounds,
  type ImageProps,
  type JSX,
  type KeyEvent,
  type MouseEvent,
  type NativeComponentProps,
  type NativeComponentRef,
  type PinchEvent,
  type ViewRef,
  type WheelEvent,
  Image,
  PanResponder,
  View,
  cleanup,
  effect,
  nativeComponent,
  nativeModule,
  pixelRatio,
  platform,
  signal,
  windowSize,
} from "nsh";
import { currentWindow } from "nsh/desktop";

// The protocol below is generated from `nsh-render-core/src/protocol.rs`;
// `cargo test -p nsh-render-core` fails when this block and the Rust
// vocabulary drift apart. Edit the Rust side, then paste its
// `typescript_declarations()` output here.
// @nsh-render-protocol begin (generated from nsh-render-core/src/protocol.rs; do not edit)
export const HOST_PROPS = ["paused", "frameRate", "renderScale"] as const;
export const HOST_EVENTS = [
  "deviceReady",
  "deviceRecovered",
  "overloadRecovered",
  "targetChanged",
  "frameStats",
  "captureReady",
  "error",
] as const;
export const HOST_COMMANDS = ["reset", "recover", "capture"] as const;

export type RenderHostProps = {
  /** Pauses frame production; the view keeps its last frame. */
  paused?: boolean;
  /** This viewport's frame-rate cap; without it the domain's fallback applies. */
  frameRate?: number;
  /**
   * Multiplier on the physical target extent, clamped to 0.25-2.0
   * (default 1.0). The effective device scale is the display's pixel ratio
   * times this, so pointer positions stay pixel-exact.
   */
  renderScale?: number;
};

export type FrameStats = {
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
  presentMode:
    | "iosurface"
    | "sharedTexture"
    | "dmaBuf"
    | "readback"
    | "upload"
    | "webgpuCanvas";
  generation: number;
  targetWidth: number;
  targetHeight: number;
  targetBytes: number;
  poolSlots: number;
  poolInFlight: number;
  presentSkipped: number;
  presentSkippedNotReady: number;
  presentSkippedCompositor: number;
  readbackBytes: number;
  /** Scene-side readback (picks and auxiliary channels), apart from presentation. */
  sceneReadbackBytes: number;
  /** Bytes the shared resource cache holds across the domain. */
  cacheBytes: number;
  updateMs: number;
  updateMsMax: number;
  encodeMs: number;
  encodeMsMax: number;
  /** 95th percentile of the window's CPU encode samples. */
  encodeMsP95: number;
  /** Average GPU frame time from timestamp queries (0 when unsupported). */
  gpuMs: number;
  gpuMsMax: number;
  gpuMsP95: number;
  presentMs: number;
  presentMsMax: number;
  /** 95th percentile of the window's presentation samples. */
  presentMsP95: number;
  slotCycleMs: number;
  slotCycleMsMax: number;
  /** The viewport's render scale (1.0 is native resolution). */
  renderScale: number;
};

/** A finished capture: either the written `path` or the PNG bytes. */
export type CaptureReady = {
  requestId: number;
  width: number;
  height: number;
  path?: string;
  pngBase64?: string;
};

export type RenderHostEvents = {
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
      /** `bgra8` and `rgba8` are SDR; `rgba16f` is HDR. */
      format: "bgra8" | "rgba8" | "rgba16f";
      colorSpace: string;
      alpha: string;
      sampleCount: number;
      maxSize: number;
      copySource: boolean;
    };
    reasons: string[];
  };
  frameStats: FrameStats;
  captureReady: CaptureReady;
  error: { code: string; message: string };
};
// @nsh-render-protocol end

/** The typed commands a render viewport's ref accepts. */
export type RenderViewportCommands = {
  /** Drops pending updates and asks the source to forget derived state. */
  reset(): void;
  /** Asks the source to rebuild whatever it derives from its device. */
  recover(): void;
  /**
   * Captures the next presented frame. The answer arrives as
   * `onCaptureReady` (or `onError` when the viewport has no pixels).
   */
  capture(requestId: number, path?: string): void;
};

/**
 * Wraps a component ref with the protocol's typed commands.
 *
 * The ref itself stays the generic `NativeComponentRef`; this helper names
 * the three commands the host interprets so application code does not spell
 * wire strings by hand.
 */
export function renderCommands(ref: NativeComponentRef): RenderViewportCommands {
  return {
    reset: () => ref.command(HOST_COMMANDS[0]),
    recover: () => ref.command(HOST_COMMANDS[1]),
    capture: (requestId: number, path?: string) =>
      ref.command(
        HOST_COMMANDS[2],
        path === undefined ? { requestId } : { requestId, path },
      ),
  };
}


/** What the application may pass besides its own props and events. */
export type RenderComponentSpec<P, E> = {
  props?: (keyof P & string)[];
  events?: (keyof E & string)[];
  /** The app's UI set, the specifier it imports the Rust crate's set by
   * (`#[native_module("app/native")]`); inert on native. */
  module?: string;
};

/** The handler an event's payload goes to: `frameStats` -> `onFrameStats`. */
const handlerName = (event: string): string =>
  `on${event.charAt(0).toUpperCase()}${event.slice(1)}`;

/**
 * Internal Windows prop carrying the window's points-to-pixels scale factor
 * (`currentWindow().state()?.scaleFactor ?? pixelRatio()`, per upstream
 * `longbridge/nsh#7852`). Kept out of `HOST_PROPS` so other platforms do not
 * marshal it and scenes never see it as a user prop.
 */
const WINDOWS_DISPLAY_SCALE_PROP = "displayScale";

/**
 * The component `name` the app registers, with the host's props and events
 * merged into `P` and `E`.
 *
 * The lists name the props and events to marshal, so they stay explicit: a
 * prop the application does not list is never sent. On Windows, the helper
 * also forwards the current window's reactive scale factor (falling back to
 * `pixelRatio()` for embedded `AppView`s or before first show) as
 * `displayScale` so the composed presenter knows the exact DPI of the window
 * hosting this viewport.
 */
export function renderComponent<P extends object = {}, E extends object = {}>(
  name: string,
  spec: {
    props?: (keyof P & string)[];
    events?: (keyof E & string)[];
    module?: string;
  } = {},
) {
  type Props = P & RenderHostProps;
  type Events = E & RenderHostEvents;
  if (platform.os === "web") {
    return webComponent<P, E>(name, spec);
  }
  const props = [...HOST_PROPS, ...(spec.props ?? [])] as unknown as (keyof Props & string)[];
  const events = [...HOST_EVENTS, ...(spec.events ?? [])] as unknown as (keyof Events & string)[];
  if (platform.os === "windows") {
    type WindowsProps = Props & { displayScale?: number };
    const winProps = [
      ...props,
      WINDOWS_DISPLAY_SCALE_PROP,
    ] as unknown as (keyof WindowsProps & string)[];
    const Native = nativeComponent<WindowsProps, Events>(name, {
      props: winProps,
      events,
    });
    return function WindowsViewport(componentProps: NativeComponentProps<Props, Events>) {
      let win: ReturnType<typeof currentWindow> | undefined;
      try {
        win = currentWindow();
      } catch {
        // Off a desktop window render scope: fall back to `pixelRatio()`.
      }
      const source = (componentProps ?? {}) as Record<string, unknown>;
      const wrapped: Record<string, unknown> = {};
      for (const key of Object.keys(source)) {
        const desc = Object.getOwnPropertyDescriptor(source, key);
        if (desc) Object.defineProperty(wrapped, key, desc);
      }
      if (!Object.prototype.hasOwnProperty.call(wrapped, WINDOWS_DISPLAY_SCALE_PROP)) {
        Object.defineProperty(wrapped, WINDOWS_DISPLAY_SCALE_PROP, {
          enumerable: true,
          configurable: true,
          get: () => win?.state()?.scaleFactor ?? pixelRatio(),
        });
      }
      return Native(wrapped as unknown as NativeComponentProps<WindowsProps, Events>);
    };
  }
  return nativeComponent<Props, Events>(name, { props, events });
}

// --- The web branch ----------------------------------------------------------------------

/** One frame as the Rust `RenderHost` posts it. */
type WebFrame = { png: Uint8Array; width: number; height: number; serial: number };

/** The modifiers a pointer command carries. */
type WebPointerModifiers = {
  shift: boolean;
  control: boolean;
  alt: boolean;
  platform: boolean;
};

const NO_MODIFIERS: WebPointerModifiers = {
  shift: false,
  control: false,
  alt: false,
  platform: false,
};

/** The Rust `RenderHost` class, as TSX uses it. */
type WebRenderHost = {
  onFrame(callback: (frame: WebFrame) => void): void;
  onEvent(callback: (name: string, data: unknown) => void): void;
  setProp(name: string, value: unknown): void;
  command(name: string, args: unknown): void;
  scroll(
    x: number,
    y: number,
    dx: number,
    dy: number,
    precise: boolean,
    modifiers: WebPointerModifiers,
  ): void;
  resize(cssWidth: number, cssHeight: number, scale: number): void;
  setIntersecting(intersecting: boolean): void;
  /**
   * Resolves the page's `<canvas>` with `domId` and keeps it for `start`;
   * returns whether the host will present into it. Called from
   * `onSurfaceReady`, before `start`.
   */
  attachCanvas(domId: string): boolean;
  start(): void;
  dispose(): void;
};

/** The app's UI set, as the web runtime exports it. */
type WebRenderModule = {
  RenderHost: new (name: string) => WebRenderHost;
};

/** The props and events of the page's host-owned `<canvas>` component. */
type RenderSurfaceProps = { surfaceId?: string };
type RenderSurfaceEvents = {
  /** The canvas is in the DOM; the host can resolve it by `domId`. */
  surfaceReady: { domId: string };
  /** The canvas entered or left the page's viewport. */
  visibilityChange: { visible: boolean };
};

/**
 * The page's render surface (`nsh-render.surface`).
 *
 * The page's `web.host` module registers this native component (see
 * `ts/web-host.js`). Its factory creates a pristine `<canvas>` and emits
 * `surfaceReady`, which is when the Rust host attaches the canvas and the
 * source starts drawing into it. Without a `web.host`, the component never
 * appears and the helper falls back to the stage 1 `<Image>`.
 */
const RenderSurface = nativeComponent<RenderSurfaceProps, RenderSurfaceEvents>(
  "nsh-render.surface",
  { props: ["surfaceId"], events: ["surfaceReady", "visibilityChange"] },
);

/** Each mounted viewport's surface id, unique within the page. */
let nextSurfaceId = 1;

/**
 * The web component: one `<canvas>` the host draws into (stage 2), or an
 * `<Image>` fed the presenter's PNG data URLs when no `web.host` provides a
 * surface (stage 1). Both paths keep the native viewport's props, events,
 * ref commands and gestures.
 *
 * The host class lives in the app's UI set, not in this module, so it is
 * resolved once per mount by the set's specifier; only a statically
 * imported set survives a packaged build, which is why the error names the
 * side-effect import.
 */
function webComponent<P extends object, E extends object>(
  name: string,
  spec: RenderComponentSpec<P, E>,
): (props: NativeComponentProps<P & RenderHostProps, E & RenderHostEvents>) => JSX.Element {
  const ownProps = [...HOST_PROPS, ...(spec.props ?? [])] as string[];
  const ownEvents = [...HOST_EVENTS, ...(spec.events ?? [])] as string[];
  // What the outer view does not receive: the component's own props and
  // event handlers (the filtering `nativeComponent` applies), and the
  // attributes this helper sets itself.
  const handled = new Set<string>([
    ...ownProps,
    ...ownEvents.map(handlerName),
    "children",
    "ref",
    "src",
    "onLayout",
    "onMouseEnter",
    "onMouseMove",
    "onMouseLeave",
    "onMouseUp",
    "onWheel",
    "onKeyDown",
    "onKeyUp",
    "onKeyPress",
    "onCompositionChange",
    "onFocus",
    "onBlur",
    "onPinch",
  ]);

  return function WebViewport(props) {
    const source = props as unknown as Record<string, unknown>;
    const host = mountHost(name, spec.module);
    const surfaceId = `nsh-render-${nextSurfaceId++}`;

    const frame = signal("");
    const measured = signal({ width: 0, height: 0 });
    /** Whether the host attached the page's canvas (stage 2). */
    const onCanvas = signal(false);
    /** Whether the `<Image>` fallback is shown (no page canvas). */
    const fallback = signal(false);
    let imageRef: ViewRef | undefined;
    let origin = { x: 0, y: 0 };
    let frameUrl: string | undefined;
    let disposed = false;
    let started = false;
    let startTimer: ReturnType<typeof setTimeout> | undefined;

    /** Starts the source once, after the canvas attached or the fallback. */
    const start = () => {
      if (started) return;
      started = true;
      if (startTimer !== undefined) {
        clearTimeout(startTimer);
        startTimer = undefined;
      }
      host.start();
    };

    /** The app's own handler for `name`, when it passed one. */
    const appHandler = (eventName: string, event: unknown) => {
      const handler = source[eventName];
      if (typeof handler === "function") (handler as (event: unknown) => void)(event);
    };

    // The whole stream of declared props, in one effect: a dynamic prop is
    // a getter on `props`, so a change re-runs this and pushes the new
    // value. A static one is read once.
    effect(() => {
      for (const prop of ownProps) host.setProp(prop, source[prop]);
    });

    // Size and scale travel together: `pixelRatio()` is reactive, so a zoom
    // or a monitor move re-reports the current layout with the new ratio.
    effect(() => {
      const { width, height } = measured();
      host.resize(width, height, pixelRatio());
    });

    // The element's intersection with the page: `measure` gives the view's
    // rect in the root view, `windowSize` the page it is clipped by. The
    // realm has no IntersectionObserver, so visibility is polled here, on
    // layout and on window resizes.
    const reportIntersection = () => {
      // On a page canvas the browser-native `IntersectionObserver` drives
      // visibility (through `onVisibilityChange`); measuring would only
      // fight it with a second, slower answer.
      if (onCanvas()) return;
      const node = imageRef;
      if (!node) {
        host.setIntersecting(false);
        return;
      }
      const view = windowSize();
      node
        .measure()
        .then((m) => {
          if (disposed) return;
          if (!m) {
            host.setIntersecting(false);
            return;
          }
          origin = { x: m.pagePosition.x, y: m.pagePosition.y };
          const { width, height } = m.bounds.size;
          host.setIntersecting(
            width > 0 && height > 0 && origin.x < view.width && origin.y < view.height &&
              origin.x + width > 0 && origin.y + height > 0,
          );
        })
        .catch(() => {
          if (!disposed) host.setIntersecting(false);
        });
    };
    effect(() => {
      // Subscribing to `windowSize` re-reports the intersection on resizes.
      windowSize();
      reportIntersection();
    });

    // The buttons the DOM currently observes held. The adapter takes this
    // array as authoritative, so a chord (left + right) stays a chord and
    // a press the host never reported still starts on its first move.
    const held = new Set<string>();

    // The modifiers last reported by any DOM event. Touch and pen payloads
    // come through the gesture layer without a modifiers field, so the last
    // change the key or mouse handlers saw is the best available truth.
    let currentModifiers: WebPointerModifiers = NO_MODIFIERS;
    const rememberModifiers = (modifiers?: WebPointerModifiers) => {
      if (modifiers) currentModifiers = modifiers;
    };

    type PointerPayload = {
      button?: string | null;
      device?: string;
      pointerId?: number;
      pressure?: number;
      tiltX?: number;
      tiltY?: number;
      modifiers?: WebPointerModifiers;
    };

    const pointer = (
      phase: "down" | "move" | "up" | "cancel" | "enter" | "leave",
      position: { x: number; y: number },
      payload: PointerPayload = {},
    ) =>
      host.command("pointer", {
        phase,
        x: position.x,
        y: position.y,
        button: payload.button ?? null,
        buttons: [...held],
        pointerId: payload.pointerId ?? 0,
        device: payload.device ?? "mouse",
        // The contract asks the mouse for no pressure; a pen or touch
        // passes the platform's real value through.
        pressure: payload.device === "mouse" ? 0 : (payload.pressure ?? 0),
        tiltX: payload.tiltX ?? 0,
        tiltY: payload.tiltY ?? 0,
        modifiers: payload.modifiers ?? currentModifiers,
      });

    /** The device kind of a DOM `pointerType`. */
    const deviceOf = (pointerType: string | undefined) =>
      pointerType === "pen" ? "pen" : pointerType === "touch" ? "touch" : "mouse";

    /** A mouse-like payload from the realm's MouseEvent. */
    const mousePayload = (e: MouseEvent): PointerPayload => {
      rememberModifiers(e.modifiers);
      return {
        device: deviceOf(e.pointerType),
        pressure: e.pressure,
        tiltX: e.tiltX,
        tiltY: e.tiltY,
        modifiers: e.modifiers,
      };
    };

    /**
     * A payload from a gesture-layer event (PanResponder): the changed
     * pointer's device, pressure, tilt and id. The gesture layer strips
     * modifiers, so the last reported set applies.
     */
    const touchPayload = (e: {
      pointerType?: string;
      pressure?: number;
      tiltX?: number;
      tiltY?: number;
      identifier?: number;
    }): PointerPayload => ({
      device: deviceOf(e.pointerType),
      pointerId: e.identifier ?? 0,
      pressure: e.pressure,
      tiltX: e.tiltX,
      tiltY: e.tiltY,
      modifiers: currentModifiers,
    });

    // Pan touches arrive as centroid positions in the root view; the
    // element's measured origin (tracked for intersection) makes them the
    // view's real local positions, not deltas.
    const local = (moveX: number, moveY: number) => ({
      x: moveX - origin.x,
      y: moveY - origin.y,
    });

    // The pan gesture of a touch or pen, and a two-finger pinch. The mouse
    // is left to `onMouseMove`/`onMouseUp`: the gesture layer strips its
    // modifiers and only claims one button, so letting it through would
    // lose them. A touchpad pinch arrives through `onPinch` (or as Control
    // + wheel, which `onWheel` forwards with its modifiers intact).
    let pinch = 0;
    let pinching = false;
    let panning = false;
    const pinchCommand = (
      phase: "begin" | "change" | "end",
      at: { x: number; y: number },
      magnification: number,
    ) =>
      host.command("pinch", {
        phase,
        x: at.x,
        y: at.y,
        magnification,
        rotation: 0,
        modifiers: currentModifiers,
      });
    const pan = PanResponder.create({
      // A mouse drag is reported by the mouse events themselves; claiming it
      // here would drop its modifiers and every button but the primary one.
      onStartShouldSetPanResponder: (e) => e.pointerType !== "mouse",
      onPanResponderGrant: (e, g) => {
        pinch = 0;
        pinching = false;
        panning = true;
        held.add("left");
        pointer("down", local(g.moveX, g.moveY), {
          button: "left",
          ...touchPayload(e),
        });
      },
      onPanResponderMove: (e, g) => {
        const at = local(g.moveX, g.moveY);
        if (e.touches.length >= 2) {
          const a = e.touches[0];
          const b = e.touches[1];
          const d = Math.hypot(a.pageX - b.pageX, a.pageY - b.pageY);
          if (!pinching) {
            // The gesture starts with the second finger: a consumer that
            // pairs begin/end never sees a change without them.
            pinching = true;
            pinchCommand("begin", at, 0);
          } else if (pinch > 0 && d > 0) {
            pinchCommand("change", at, Math.log(d / pinch));
          }
          pinch = d;
          return;
        }
        if (pinching) {
          pinching = false;
          pinch = 0;
          pinchCommand("end", at, 0);
        }
        if (panning) pointer("move", at, touchPayload(e));
      },
      onPanResponderRelease: (e, g) => {
        const at = local(g.moveX, g.moveY);
        if (pinching) {
          pinching = false;
          pinch = 0;
          pinchCommand("end", at, 0);
        }
        panning = false;
        held.delete("left");
        pointer("up", at, { button: "left", ...touchPayload(e) });
      },
      onPanResponderTerminate: (e, g) => {
        const at = local(g.moveX, g.moveY);
        if (pinching) {
          pinching = false;
          pinch = 0;
          pinchCommand("end", at, 0);
        }
        panning = false;
        held.delete("left");
        pointer("cancel", at, touchPayload(e));
      },
    });

    // The presenter pushes frames; register the callbacks, then start the
    // source. Frames and events arrive until the view is disposed. A frame
    // is PNG bytes, shown through a Blob URL: no base64 and no string copy
    // across the wasm boundary, and the previous URL is revoked as it is
    // replaced.
    host.onFrame((rendered) => {
      if (disposed) return;
      const url = URL.createObjectURL(new Blob([rendered.png], { type: "image/png" }));
      frame.set(url);
      if (frameUrl) URL.revokeObjectURL(frameUrl);
      frameUrl = url;
    });
    host.onEvent((eventName, data) => {
      if (!disposed) appHandler(handlerName(eventName), data);
    });

    // The page's `nsh-render.surface` component emitted `surfaceReady`: the
    // canvas is in the DOM, so the host resolves it and the source will draw
    // into it. Without a `web.host` the event never fires and the stage 1
    // `<Image>` path takes over after the fallback delay.
    const onSurfaceReady = ({ domId }: { domId: string }) => {
      if (disposed) return;
      const attached = host.attachCanvas(domId);
      onCanvas.set(attached);
      fallback.set(!attached);
      start();
    };
    const onVisibilityChange = ({ visible }: { visible: boolean }) => {
      if (!disposed && onCanvas()) host.setIntersecting(visible);
    };
    startTimer = setTimeout(() => {
      if (!started) {
        fallback.set(true);
        start();
      }
    }, 120);

    cleanup(() => {
      disposed = true;
      if (startTimer !== undefined) clearTimeout(startTimer);
      if (frameUrl) URL.revokeObjectURL(frameUrl);
      host.dispose();
    });

    // The native component's ref: `command` reaches the class, `measure`
    // the image's node. The rest of `NativeComponentRef` grows when an app
    // asks for it.
    const shim = {
      command: (commandName: string, args?: unknown) => host.command(commandName, args ?? {}),
      measure: () => (imageRef ? imageRef.measure() : Promise.resolve(null)),
      reset: () => host.command(HOST_COMMANDS[0], {}),
      recover: () => host.command(HOST_COMMANDS[1], {}),
      capture: (requestId: number, path?: string) =>
        host.command(
          HOST_COMMANDS[2],
          path === undefined ? { requestId } : { requestId, path },
        ),
    } as unknown as NativeComponentRef & RenderViewportCommands;
    const attachRef = (node: ViewRef | undefined) => {
      imageRef = node;
      reportIntersection();
      const ref = props.ref;
      if (typeof ref === "function") ref(shim);
      else if (ref) (ref as unknown as { current?: NativeComponentRef }).current = shim;
    };

    // The view props the component does not own go to the outer `<View>` as
    // getters, so a dynamic one keeps updating without this helper reading
    // it. The canvas (or the `<Image>` fallback) is its child; the outer view
    // owns every gesture and its ref measures the viewport.
    const viewProps: Record<string, unknown> = {};
    for (const key of Object.keys(source)) {
      if (handled.has(key)) continue;
      Object.defineProperty(viewProps, key, {
        enumerable: true,
        get: () => source[key],
      });
    }
    Object.assign(viewProps, pan.panHandlers);
    viewProps.ref = (node: ViewRef) => attachRef(node);
    viewProps.onLayout = (e: { bounds: Bounds }) => {
      measured.set(e.bounds.size);
      reportIntersection();
      appHandler("onLayout", e);
    };
    // A pointer that enters or leaves reports the transition; a move is a
    // hover sample when no button is down, and the pan responder owns the
    // primary button's drag so its deltas are not sent twice.
    viewProps.onMouseEnter = (e: MouseEvent) => {
      appHandler("onMouseEnter", e);
      pointer("enter", e.position, mousePayload(e));
    };
    viewProps.onMouseLeave = (e: MouseEvent) => {
      appHandler("onMouseLeave", e);
      pointer("leave", e.position, mousePayload(e));
    };
    viewProps.onMouseMove = (e: MouseEvent) => {
      appHandler("onMouseMove", e);
      if (panning) return;
      const pressed = e.pressedButton;
      if (pressed && !held.has(pressed)) held.add(pressed);
      if (!pressed && held.size > 0) {
        // The release went to another view: the adapter ends the gesture.
        held.clear();
      }
      pointer("move", e.position, mousePayload(e));
    };
    viewProps.onMouseUp = (e: MouseEvent) => {
      appHandler("onMouseUp", e);
      const button = e.button;
      if (!button) return;
      // The mouse is never panning; a touch's release is the gesture
      // layer's.
      if (button === "left" && panning) return;
      // Report every release, including a secondary or middle button whose
      // press the gesture layer did not observe: a consumer must not be
      // left holding a button the user let go of.
      held.delete(button);
      pointer("up", e.position, { button, ...mousePayload(e) });
    };
    viewProps.onWheel = (e: WheelEvent) => {
      appHandler("onWheel", e);
      // As the platform's own wheel zoom scales deltas: a line is about
      // 33 points, precise deltas are points already. The precise flag and
      // the modifiers are the payload's, never hardcoded.
      const factor = e.deltaMode === "lines" ? 33 : 1;
      host.scroll(
        e.position.x,
        e.position.y,
        e.delta.x * factor,
        e.delta.y * factor,
        e.deltaMode !== "lines",
        e.modifiers,
      );
    };
    viewProps.onKeyDown = (e: KeyEvent) => {
      appHandler("onKeyDown", e);
      rememberModifiers(e.modifiers);
      host.command("key", {
        phase: e.repeat ? "repeat" : "down",
        key: e.code || e.key,
        modifiers: e.modifiers,
      });
    };
    viewProps.onKeyUp = (e: KeyEvent) => {
      appHandler("onKeyUp", e);
      rememberModifiers(e.modifiers);
      host.command("key", {
        phase: "up",
        key: e.code || e.key,
        modifiers: e.modifiers,
      });
    };
    // Printable text and an input method's composition travel as `text`, so
    // an application draws the characters the keyboard produced rather than
    // reconstructing them from key codes.
    viewProps.onKeyPress = (e: { key: string }) => {
      appHandler("onKeyPress", e);
      if (typeof e.key === "string" && e.key.length === 1) {
        host.command("text", { text: e.key, composition: "commit" });
      }
    };
    viewProps.onCompositionChange = (e: { composing: boolean; text: string }) => {
      appHandler("onCompositionChange", e);
      if (e.composing) {
        host.command("text", {
          text: e.text,
          composition: "preedit",
          cursor: e.text.length,
        });
      } else if (e.text) {
        // The committed text: what the input method accepted.
        host.command("text", { text: e.text, composition: "commit" });
      } else {
        host.command("text", { text: "", composition: "cancel" });
      }
    };
    viewProps.onFocus = () => {
      appHandler("onFocus", undefined);
      host.command("focus", { focused: true });
    };
    viewProps.onBlur = () => {
      appHandler("onBlur", undefined);
      host.command("focus", { focused: false });
    };
    viewProps.onPinch = (e: PinchEvent) => {
      appHandler("onPinch", e);
      host.command("pinch", {
        phase: e.phase,
        x: e.position.x,
        y: e.position.y,
        magnification: e.delta,
        rotation: 0,
        modifiers: e.modifiers,
      });
    };

    // Stage 1 fallback: the presenter's PNG frames through a `Blob` URL. The
    // previous URL is revoked as it is replaced, and the image is only
    // mounted when no page canvas was attached.
    const imageProps: Record<string, unknown> = {};
    for (const key of Object.keys(source)) {
      if (handled.has(key) || key === "style") continue;
      Object.defineProperty(imageProps, key, {
        enumerable: true,
        get: () => source[key],
      });
    }
    Object.defineProperty(imageProps, "src", {
      enumerable: true,
      get: () => frame(),
    });
    imageProps.style = { flex: 1, objectFit: "cover" };

    viewProps.children = fallback()
      ? Image(imageProps as ImageProps)
      : // The native component's host view has no intrinsic size: its
        // `<canvas>` is absolutely positioned. `flex: 1` makes it fill the
        // outer view, so the canvas gets the viewport's real box.
        RenderSurface({
          surfaceId,
          style: { flex: 1 },
          onSurfaceReady,
          onVisibilityChange,
        });
    return View(viewProps as unknown as Parameters<typeof View>[0]);
  };
}

/** The app's `RenderHost` for `name`, through the UI set `module`. */
function mountHost(name: string, module: string | undefined): WebRenderHost {
  if (!module) {
    throw new Error(
      "renderComponent: the web runtime needs the app's UI set; pass " +
        '`{ module: "app/native" }` naming it, and `import "app/native"` for its ' +
        "side effect so a packaged build keeps it",
    );
  }
  let set: WebRenderModule;
  try {
    set = nativeModule<WebRenderModule>(module);
  } catch (error) {
    throw new Error(
      `renderComponent: nothing is registered as \`${module}\`; import ` +
        `"${module}" for its side effect so a packaged build keeps it ` +
        `(${error instanceof Error ? error.message : String(error)})`,
    );
  }
  if (typeof set.RenderHost !== "function") {
    throw new Error(
      `renderComponent: the UI set \`${module}\` has no RenderHost class; ` +
        "the app's `#[native_module]` must call `__nsh_render_components_web`",
    );
  }
  return new set.RenderHost(name);
}
