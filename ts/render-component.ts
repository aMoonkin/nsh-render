/**
 * The protocol every render viewport shares, and the component helper that
 * adds it to an application's own props and events.
 *
 * The host reads `paused` and `frameRate` from every viewport it registers and
 * raises the six events below; `nativeComponent` wants each name declared, so
 * without this module every application repeats them. Declare only what you
 * own and pass it to `renderComponent`.
 *
 * On the web the same call mounts the same source through the app's UI set:
 * pass `module`, the set's specifier, and import it once for its side effect
 * so a packaged build keeps it.
 */

import {
  type Bounds,
  type ImageProps,
  type JSX,
  type MouseEvent,
  type NativeComponentProps,
  type NativeComponentRef,
  type ViewRef,
  type WheelEvent,
  Image,
  PanResponder,
  cleanup,
  effect,
  nativeComponent,
  nativeModule,
  pixelRatio,
  platform,
  signal,
  windowSize,
} from "nsh";

/** Props the host reads from every viewport. */
export type RenderHostProps = {
  /** Pauses frame production; the view keeps its last frame. */
  paused?: boolean;
  /** This viewport's frame-rate cap; without it the domain's fallback applies. */
  frameRate?: number;
};

/** What the host reports after a submitted or displayed frame. */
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
  presentMode: "iosurface" | "sharedTexture" | "dmaBuf" | "readback" | "upload";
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

/** Events the host raises on every viewport. */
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
      format: string;
      colorSpace: string;
      alpha: string;
      sampleCount: number;
      maxSize: number;
      copySource: boolean;
    };
    reasons: string[];
  };
  frameStats: FrameStats;
  error: { code: string; message: string };
};

/** What the application may pass besides its own props and events. */
export type RenderComponentSpec<P, E> = {
  props?: (keyof P & string)[];
  events?: (keyof E & string)[];
  /** The app's UI set, the specifier it imports the Rust crate's set by
   * (`#[native_module("app/native")]`); inert on native. */
  module?: string;
};

const HOST_PROPS = ["paused", "frameRate"] as const;

const HOST_EVENTS = [
  "deviceReady",
  "deviceRecovered",
  "overloadRecovered",
  "targetChanged",
  "frameStats",
  "error",
] as const;

/** The handler an event's payload goes to: `frameStats` -> `onFrameStats`. */
const handlerName = (event: string): string =>
  `on${event.charAt(0).toUpperCase()}${event.slice(1)}`;

/**
 * The component `name` the app registers, with the host's props and events
 * merged into `P` and `E`.
 *
 * The lists name the props and events to marshal, so they stay explicit: a
 * prop the application does not list is never sent.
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
  scroll(x: number, y: number, dx: number, dy: number): void;
  resize(cssWidth: number, cssHeight: number, scale: number): void;
  setIntersecting(intersecting: boolean): void;
  start(): void;
  dispose(): void;
};

/** The app's UI set, as the web runtime exports it. */
type WebRenderModule = {
  RenderHost: new (name: string) => WebRenderHost;
};

/**
 * The web component: one `<Image>` fed the presenter's PNG data URLs, with
 * the native viewport's props, events, ref commands and gestures.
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
  // What `<Image>` does not receive: the component's own props and event
  // handlers (the filtering `nativeComponent` applies), and the attributes
  // this helper sets itself.
  const handled = new Set<string>([
    ...ownProps,
    ...ownEvents.map(handlerName),
    "children",
    "ref",
    "src",
    "onLayout",
    "onMouseMove",
    "onMouseUp",
    "onWheel",
  ]);

  return function WebViewport(props) {
    const source = props as unknown as Record<string, unknown>;
    const host = mountHost(name, spec.module);

    const frame = signal("");
    const measured = signal({ width: 0, height: 0 });
    let imageRef: ViewRef | undefined;
    let origin = { x: 0, y: 0 };
    let frameUrl: string | undefined;
    let disposed = false;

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
      const node = imageRef;
      if (!node) {
        host.setIntersecting(false);
        return;
      }
      const view = windowSize();
      node
        .measure()
        .then((m) => {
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
        .catch(() => host.setIntersecting(false));
    };
    effect(() => {
      // Subscribing to `windowSize` re-reports the intersection on resizes.
      windowSize();
      reportIntersection();
    });

    const pointer = (
      phase: "down" | "move" | "up" | "cancel",
      position: { x: number; y: number },
      button: string | null,
      pressed: string | null,
      modifiers: WebPointerModifiers = NO_MODIFIERS,
    ) =>
      host.command("pointer", {
        phase,
        x: position.x,
        y: position.y,
        button,
        pressed,
        modifiers,
      });

    // Pan touches arrive as centroid positions in the root view; the
    // element's measured origin (tracked for intersection) makes them the
    // view's real local positions, not deltas.
    const local = (moveX: number, moveY: number) => ({
      x: moveX - origin.x,
      y: moveY - origin.y,
    });

    // The primary button and pinch, as the demo's viewport proves: a pinch
    // reports its ratio as wheel points and sends no pointer input.
    let pinch = 0;
    const pan = PanResponder.create({
      onStartShouldSetPanResponder: () => true,
      onPanResponderGrant: (_e, g) => {
        pinch = 0;
        pointer("down", local(g.moveX, g.moveY), "left", null);
      },
      onPanResponderMove: (e, g) => {
        if (e.touches.length >= 2) {
          const a = e.touches[0];
          const b = e.touches[1];
          const d = Math.hypot(a.pageX - b.pageX, a.pageY - b.pageY);
          const at = local(g.moveX, g.moveY);
          if (pinch > 0 && d > 0) host.scroll(at.x, at.y, 0, Math.log(d / pinch) / 0.012);
          pinch = d;
          return;
        }
        pinch = 0;
        pointer("move", local(g.moveX, g.moveY), null, "left");
      },
      onPanResponderRelease: (_e, g) => pointer("up", local(g.moveX, g.moveY), "left", null),
      onPanResponderTerminate: (_e, g) => pointer("up", local(g.moveX, g.moveY), "left", null),
    });

    // The other buttons: a right or middle press starts its drag on the
    // first move, as the Windows host reports it.
    let held: string | undefined;
    const dragButton = (
      pressed: string | null,
      position: { x: number; y: number },
      modifiers: WebPointerModifiers,
    ) => {
      if (!pressed || pressed === "left") {
        if (held) {
          pointer("up", position, held, null, modifiers);
          held = undefined;
        }
        return;
      }
      if (held !== pressed) {
        held = pressed;
        pointer("down", position, pressed, null, modifiers);
        return;
      }
      pointer("move", position, null, pressed, modifiers);
    };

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
    host.start();
    cleanup(() => {
      disposed = true;
      if (frameUrl) URL.revokeObjectURL(frameUrl);
      host.dispose();
    });

    // The native component's ref: `command` reaches the class, `measure`
    // the image's node. The rest of `NativeComponentRef` grows when an app
    // asks for it.
    const shim = {
      command: (commandName: string, args?: unknown) => host.command(commandName, args ?? {}),
      measure: () => (imageRef ? imageRef.measure() : Promise.resolve(null)),
    } as unknown as NativeComponentRef;
    const attachRef = (node: ViewRef | undefined) => {
      imageRef = node;
      reportIntersection();
      const ref = props.ref;
      if (typeof ref === "function") ref(shim);
      else if (ref) (ref as unknown as { current?: NativeComponentRef }).current = shim;
    };

    // The view props the component does not own go to `<Image>` as getters,
    // so a dynamic one keeps updating without this helper reading it.
    // `Image` is a host component value: calling it is the `<Image>` path,
    // and the runtime reads these getters under its own render effect.
    const imageProps: Record<string, unknown> = {};
    for (const key of Object.keys(source)) {
      if (handled.has(key)) continue;
      Object.defineProperty(imageProps, key, {
        enumerable: true,
        get: () => source[key],
      });
    }
    Object.assign(imageProps, pan.panHandlers);
    imageProps.ref = (node: ViewRef) => attachRef(node);
    Object.defineProperty(imageProps, "src", {
      enumerable: true,
      get: () => frame(),
    });
    imageProps.onLayout = (e: { bounds: Bounds }) => {
      measured.set(e.bounds.size);
      reportIntersection();
      appHandler("onLayout", e);
    };
    imageProps.onMouseMove = (e: MouseEvent) => {
      appHandler("onMouseMove", e);
      dragButton(e.pressedButton, e.position, e.modifiers);
    };
    imageProps.onMouseUp = (e: MouseEvent) => {
      appHandler("onMouseUp", e);
      if (held && e.button === held) {
        pointer("up", e.position, held, null, e.modifiers);
        held = undefined;
      }
    };
    imageProps.onWheel = (e: WheelEvent) => {
      appHandler("onWheel", e);
      // As the platform's own wheel zoom scales deltas: a line is about
      // 33 points, precise deltas are points already.
      const factor = e.deltaMode === "lines" ? 33 : 1;
      host.scroll(e.position.x, e.position.y, e.delta.x * factor, e.delta.y * factor);
    };
    return Image(imageProps as ImageProps);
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
