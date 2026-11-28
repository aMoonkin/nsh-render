/**
 * The protocol every render viewport shares, and the component helper that
 * adds it to an application's own props and events.
 *
 * The host reads `paused` and `frameRate` from every viewport it registers and
 * raises the six events below; `nativeComponent` wants each name declared, so
 * without this module every application repeats them. Declare only what you
 * own and pass it to `renderComponent`.
 */

import { nativeComponent } from "nsh";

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

const HOST_PROPS = ["paused", "frameRate"] as const;

const HOST_EVENTS = [
  "deviceReady",
  "deviceRecovered",
  "overloadRecovered",
  "targetChanged",
  "frameStats",
  "error",
] as const;

/**
 * The component `name` the app registers, with the host's props and events
 * merged into `P` and `E`.
 *
 * The lists name the props and events to marshal, so they stay explicit: a
 * prop the application does not list is never sent.
 */
export function renderComponent<P extends object = {}, E extends object = {}>(
  name: string,
  spec: { props?: (keyof P & string)[]; events?: (keyof E & string)[] } = {},
) {
  type Props = P & RenderHostProps;
  type Events = E & RenderHostEvents;
  const props = [...HOST_PROPS, ...(spec.props ?? [])] as unknown as (keyof Props & string)[];
  const events = [...HOST_EVENTS, ...(spec.events ?? [])] as unknown as (keyof Events & string)[];
  return nativeComponent<Props, Events>(name, { props, events });
}
