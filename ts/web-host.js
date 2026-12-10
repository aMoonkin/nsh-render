// The page's render surface for NSH render viewports.
//
// `nsh-render-web` presents a viewport through a browser `<canvas>`: the
// Rust host resolves the element by id and configures a WebGPU surface over
// it (or writes CPU pixels with `putImageData`). NSH's native components are
// HTML elements the page creates, so this module registers one factory under
// `nsh-render.surface`, before the app runs.
//
// Copy this file into an app's directory. `nsh package --target web` copies
// `nsh.json`'s `web.host` module as it is, so the file must be self-contained
// (no imports): the same code is what a published app runs.

/**
 * Registers the `nsh-render.surface` native component on `player`.
 *
 * The factory creates a pristine `<canvas>` and emits `surfaceReady` with its
 * id once the host sends `surfaceId` (the element is in the DOM by then, so
 * the Rust side can resolve it). `pointer-events: none` keeps NSH's input
 * handling on the outer `<View>`: the app's orbit, pan, zoom, keys and IME
 * keep working, and the canvas never becomes an input target.
 *
 * A browser-native `IntersectionObserver` drives visibility; the Rust host
 * turns it into the source's visible/hidden state.
 */
export function registerRenderSurface(player) {
  player.registerComponent("nsh-render.surface", (ctx) => {
    const canvas = document.createElement("canvas");
    canvas.style.width = "100%";
    canvas.style.height = "100%";
    canvas.style.display = "block";
    // The app's outer <View> owns every pointer, wheel, touch and key event.
    canvas.style.pointerEvents = "none";

    let observer = null;
    let ready = false;
    let destroyed = false;

    const observe = () => {
      if (observer || destroyed || typeof IntersectionObserver !== "function") {
        return;
      }
      observer = new IntersectionObserver((entries) => {
        const entry = entries[entries.length - 1];
        if (entry) ctx.emit("visibilityChange", { visible: entry.isIntersecting });
      });
      observer.observe(canvas);
    };

    return {
      element: canvas,
      setProp(name, value) {
        if (name !== "surfaceId" || value === undefined || value === null) return;
        canvas.id = "nsh-render-surface-" + value;
        observe();
        if (!ready) {
          ready = true;
          ctx.emit("surfaceReady", { domId: canvas.id });
        }
      },
      destroy() {
        destroyed = true;
        observer?.disconnect();
        observer = null;
      },
    };
  });
}

/**
 * The page host. `nsh.json`'s `web.host` module runs before the app starts;
 * returning an object with a `call` function is what makes the app load.
 * This host answers no functions — the render surface needs none — so a call
 * rejects with a clear message.
 */
export function createHost(player) {
  registerRenderSurface(player);
  return {
    call(name) {
      return Promise.reject(new Error(`no host function ${name}`));
    },
  };
}
