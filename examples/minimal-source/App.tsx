import { mount, Text, View } from "nsh";
import "minimal-source/native";
import { renderComponent } from "../../ts/render-component";

/** One viewport; native/src/lib.rs registers a driven CPU gradient source. */
const Viewport = renderComponent("app.viewport", {
  module: "minimal-source/native",
});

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
