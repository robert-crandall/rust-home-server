import { render } from "@solidjs/web";
import { App } from "./App";
import "./app.css";
import { registerServiceWorker } from "./lib/offline/sw-register";

const root = document.getElementById("app");
if (!root) {
  throw new Error("Missing #app mount element");
}

registerServiceWorker();
render(() => <App />, root);
