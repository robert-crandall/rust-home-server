import { afterEach } from "vitest";
import { resetMemoryOfflineStorage } from "./lib/offline/storage";
import { resetSwUpdateStateForTests } from "./lib/offline/store";

afterEach(() => {
  document.body.innerHTML = "";
  document.documentElement.removeAttribute("data-theme");
  localStorage.clear();
  resetMemoryOfflineStorage();
  resetSwUpdateStateForTests();
});
