import {
  type NativeComponentRef,
  mount,
  nativeComponent,
  signal,
  Text,
  View,
} from "nsh";
import { Button as BaseButton } from "nsh/base";

type ViewportProps = {
  turntable?: boolean;
  paused?: boolean;
  shading?: "material" | "normals";
};

type ViewportEvents = {
  deviceReady: { domainId: number; backend: string };
  selectionChange: { ids: string[] };
  cameraChange: { yaw: number; pitch: number; distance: number };
  frameStats: {
    submitted: number;
    displayed: number;
    coalesced: number;
    dropped: number;
  };
  error: { code: string; message: string };
};

/** The wgpu scene implemented in native/src/DccScene.rs. */
const Viewport = nativeComponent<ViewportProps, ViewportEvents>("dcc.viewport", {
  props: ["turntable", "paused", "shading"],
  events: ["deviceReady", "selectionChange", "cameraChange", "frameStats", "error"],
});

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
  const normals = signal(false);
  const camera = signal("Orbit: drag · Zoom: wheel");
  const selection = signal("Nothing selected");
  const frames = signal("GPU starting…");
  let viewport: NativeComponentRef | undefined;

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
        <Text style={{ color: "#64748b", fontSize: 12 }}>TSX UI · Rust wgpu · Metal</Text>
      </View>

      <View style={{ flex: 1, flexDirection: "row" }}>
        <View style={{ flex: 1, flexDirection: "column" }}>
          <Viewport
            ref={(node) => (viewport = node)}
            turntable={turntable()}
            paused={!turntable()}
            shading={normals() ? "normals" : "material"}
            onDeviceReady={({ domainId, backend }) => {
              console.log(`viewport attached to shared device domain ${domainId} (${backend})`);
            }}
            onSelectionChange={({ ids }) => {
              selection.set(`Selected · ${ids.join(", ")}`);
            }}
            onCameraChange={({ yaw, pitch, distance }) => {
              camera.set(
                `Camera · yaw ${yaw.toFixed(2)} · pitch ${pitch.toFixed(2)} · d ${distance.toFixed(1)}`,
              );
            }}
            onFrameStats={({ submitted, displayed }) => {
              frames.set(`GPU · ${displayed} presented / ${submitted} submitted`);
            }}
            onError={({ message }) => frames.set(`Render error · ${message}`)}
            style={{ flex: 1 }}
          />
          <Viewport
            turntable={false}
            paused
            shading="normals"
            onDeviceReady={({ domainId, backend }) => {
              console.log(`second viewport attached to shared device domain ${domainId} (${backend})`);
            }}
            style={{ flex: 1 }}
          />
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
            <Text style={{ color: "#7d8ba1", fontSize: 12 }}>Mesh · PBR material</Text>
            <Text style={{ color: "#f39a54", fontSize: 12 }}>{selection()}</Text>
          </View>

          <View style={{ gap: 8 }}>
            <SectionTitle>DISPLAY</SectionTitle>
            <Button title="Reset camera" onPress={() => viewport?.command("resetCamera", {})} />
            <Button
              title={turntable() ? "Pause turntable" : "Resume turntable"}
              onPress={() => turntable.set(!turntable())}
            />
            <Button
              title={normals() ? "Material colors" : "Normal colors"}
              onPress={() => normals.set(!normals())}
            />
          </View>

          <View style={{ gap: 6 }}>
            <SectionTitle>STATUS</SectionTitle>
            <Text style={{ color: "#94a3b8", fontSize: 11 }}>{camera()}</Text>
            <Text style={{ color: "#94a3b8", fontSize: 11 }}>{frames()}</Text>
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
          App.tsx · native/DccScene.rs · Shared device domain · IOSurface
        </Text>
      </View>
    </View>
  );
}

mount(App);
