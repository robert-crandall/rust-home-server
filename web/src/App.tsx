import { For, onSettled, Show } from "solid-js";
import { AppShell } from "./components/AppShell";
import { AuthScreen } from "./components/AuthScreen";
import { AuthProvider, useAuth } from "./lib/auth";

function RootContent() {
  const auth = useAuth();
  const signedInList = () => {
    const u = auth.user();
    return u ? [u] : [];
  };

  return (
    <Show
      when={auth.ready()}
      fallback={
        <div class="min-h-dvh flex items-center justify-center text-muted">
          Loading workspace...
        </div>
      }
    >
      <For each={signedInList()} keyed={(u) => u.id} fallback={<AuthScreen />}>
        {(signedInUser) => <AppShell user={signedInUser()} />}
      </For>
    </Show>
  );
}

export function App() {
  onSettled(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
      return;
    }
    // iOS Safari/PWA ignores user-scalable=no for manual pinch-zoom; blocking
    // WebKit gesture events on coarse-pointer devices locks native app scale
    // without affecting macOS trackpad zoom.
    const preventPinchZoom = (e: Event) => {
      if (window.matchMedia("(pointer: coarse)").matches) {
        e.preventDefault();
      }
    };
    document.addEventListener("gesturestart", preventPinchZoom, { passive: false });
    document.addEventListener("gesturechange", preventPinchZoom, { passive: false });
    return () => {
      document.removeEventListener("gesturestart", preventPinchZoom);
      document.removeEventListener("gesturechange", preventPinchZoom);
    };
  });

  return (
    <AuthProvider>
      <RootContent />
    </AuthProvider>
  );
}
