import { createApp } from "vue";
import { createPinia } from "pinia";
import { getCurrentWindow } from "@tauri-apps/api/window";
import App from "./App.vue";
import SidebarApp from "./SidebarApp.vue";
import "./styles/global.css";

// The same bundle serves two windows: the browser chrome (default) and the
// standalone AI sidebar. Branch on the Tauri window label ("sidebar") rather
// than a URL param so it works identically in dev and production.
const label = getCurrentWindow().label;

if (label === "sidebar") {
  createApp(SidebarApp).use(createPinia()).mount("#app");
} else {
  createApp(App).use(createPinia()).mount("#app");
}
