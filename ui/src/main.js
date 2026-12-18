import { mount } from "svelte";
import "./app.css";
import App from "./App.svelte";
import { captureTokenFromFragment } from "./lib/auth-token.js";
import { registerServiceWorker } from "./lib/pwa.js";
import { shellAvailable } from "./lib/native.js";

// `xpst ui` opens this page with the dashboard API token in the URL fragment
// (`#xpst_token=…`). Consume it before the router mounts: the token is stored
// for the tab session and removed from the address bar, and the hash is
// rewritten to the landing route.
captureTokenFromFragment();

const app = mount(App, { target: document.getElementById("app") });

// Shell-only service worker, production builds only: dev keeps HMR, an
// insecure context (LAN HTTP) cannot register a worker at all, and the desktop
// shell is already an installed app on a per-launch port. The worker never
// caches /api/*, /health or /state — see ui/public/sw.js.
registerServiceWorker({
  isProduction: import.meta.env.PROD,
  shell: shellAvailable(),
  navigatorObject: navigator,
  windowObject: window,
});

export default app;
