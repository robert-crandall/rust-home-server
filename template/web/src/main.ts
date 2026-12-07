import { mount } from "svelte";
import App from "./App.svelte";
import "./app.css";
import { registerServiceWorker } from "./lib/offline/sw-register";

const root = document.getElementById("app");
if (!root) {
  throw new Error("Missing #app mount element");
}

registerServiceWorker();
mount(App, { target: root });
