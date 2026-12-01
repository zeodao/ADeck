/**
 * The browser entry point: one REST client, one live store, one shell.
 *
 * Everything the console needs from the environment is constructed here — the `fetch` the client
 * uses, the `EventSource` the store subscribes with — so `App` and every view stay injectable and a
 * test can render them without a network.
 */
import { createRoot } from "react-dom/client";

import "./styles.css";
import { App } from "./App";
import { PanelClient } from "./api/client";
import { SseStore } from "./api/sse_store";

const container = document.getElementById("root");
if (container === null) {
  throw new Error("panel-web needs an index.html providing #root");
}

const client = new PanelClient();
const store = new SseStore({ client });

createRoot(container).render(<App client={client} store={store} />);
