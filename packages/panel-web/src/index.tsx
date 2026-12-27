/**
 * The browser entry point: initializes theme & i18n, connects one REST client and one live store,
 * and mounts `<App />`.
 *
 * Everything the console needs from the environment is constructed here — the `fetch` the client
 * uses, the `EventSource` the store subscribes with — so `App` and every view stay injectable and a
 * test can render them without a network.
 */
import { createRoot } from "react-dom/client";
import { I18nextProvider } from "react-i18next";

import "@fontsource-variable/inter";
import "@fontsource-variable/jetbrains-mono";
import "./styles.css";
import { App } from "./App";
import { PanelClient } from "./api/client";
import { SseStore } from "./api/sse_store";
import { i18n, initI18n } from "./i18n";
import { initTheme } from "./lib/theme";

initTheme();
initI18n();

const container = document.getElementById("root");
if (container === null) {
  throw new Error("panel-web needs an index.html providing #root");
}

const client = new PanelClient();
const store = new SseStore({ client });

createRoot(container).render(
  <I18nextProvider i18n={i18n}>
    <App client={client} store={store} />
  </I18nextProvider>,
);
