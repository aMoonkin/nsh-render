import { mount, signal, Text, View } from "nsh";
import "minimal-source/native";
import { renderComponent } from "../../ts/render-component";

/** The `frameStats` payload fields this example reports on. */
type FrameStats = {
  presentMode: string;
  effectiveRate: number;
  readbackBytes: number;
};

/** One viewport; native/src/lib.rs registers a driven CPU gradient source. */
const Viewport = renderComponent("app.viewport", {
  module: "minimal-source/native",
});

function App() {
  const line = signal("waiting for a frame");
  return (
    <View
      style={{
        flex: 1,
        flexDirection: "column",
        backgroundColor: "#11151d",
      }}
    >
      <View
        style={{
          height: 40,
          flexDirection: "row",
          alignItems: "center",
          justifyContent: "center",
          gap: 16,
        }}
      >
        <Text style={{ color: "#94a3b8", fontSize: 12 }}>MINIMAL FRAME SOURCE</Text>
        <Text style={{ color: "#e35f21", fontSize: 12 }}>{line()}</Text>
      </View>
      <Viewport
        style={{ flex: 1 }}
        onError={({ message }: { message: string }) => line.set(`error · ${message}`)}
        onFrameStats={({ presentMode, effectiveRate, readbackBytes }: FrameStats) =>
          line.set(
            `${presentMode} · ${effectiveRate.toFixed(0)} fps · ${(
              readbackBytes / 1_000_000
            ).toFixed(2)} MB readback`,
          )
        }
      />
    </View>
  );
}

mount(App);
