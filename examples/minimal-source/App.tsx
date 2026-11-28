import { mount, nativeComponent, Text, View } from "nsh";

/** One viewport; native/src/lib.rs registers a pushing CPU gradient source. */
const Viewport = nativeComponent("app.viewport", { props: [] });

function App() {
  return (
    <View
      style={{
        flex: 1,
        flexDirection: "column",
        backgroundColor: "#11151d",
      }}
    >
      <View style={{ height: 40, alignItems: "center", justifyContent: "center" }}>
        <Text style={{ color: "#94a3b8", fontSize: 12 }}>MINIMAL FRAME SOURCE</Text>
      </View>
      <Viewport style={{ flex: 1 }} />
    </View>
  );
}

mount(App);
