import { mount, Text, View } from "nsh";
import "vulkan-source/native";
import { renderComponent } from "../../ts/render-component";

/** One viewport; native/src/lib.rs registers a Vulkan frame source. */
const Viewport = renderComponent("vulkan.viewport", {
  module: "vulkan-source/native",
});

function App() {
  return (
    <View
      style={{
        flex: 1,
        flexDirection: "column",
        backgroundColor: "#0b0d12",
      }}
    >
      <View style={{ height: 36, alignItems: "center", justifyContent: "center" }}>
        <Text style={{ color: "#8b93a7", fontSize: 12 }}>VULKAN (GPU) · FRAME SOURCE</Text>
      </View>
      <Viewport style={{ flex: 1 }} />
    </View>
  );
}

mount(App);
