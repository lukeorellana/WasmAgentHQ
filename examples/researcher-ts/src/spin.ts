import { get } from "@spinframework/spin-variables";
import { handle } from "./index.js";

globalThis.addEventListener("fetch", (event: Event) => {
  if ("request" in event && "respondWith" in event &&
      typeof event.respondWith === "function" && event.request instanceof Request) {
    const gateway = get("gateway_url");
    event.respondWith(gateway
      ? handle(event.request, fetch, gateway)
      : Promise.resolve(new Response("gateway configuration unavailable", { status: 500 })));
  }
});
