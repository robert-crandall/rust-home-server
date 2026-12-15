import { afterEach, beforeEach } from "vitest";
import { resetMemoryOfflineStorage } from "./lib/offline/storage";
import { resetSwUpdateStateForTests } from "./lib/offline/store.svelte";
import { installFakeIndexedDb, resetFakeIndexedDb } from "./lib/offline/test-idb";

beforeEach(() => {
  installFakeIndexedDb();
});

afterEach(() => {
  document.body.innerHTML = "";
  document.documentElement.removeAttribute("data-theme");
  localStorage.clear();
  sessionStorage.clear();
  resetMemoryOfflineStorage();
  resetFakeIndexedDb();
  resetSwUpdateStateForTests();
});
