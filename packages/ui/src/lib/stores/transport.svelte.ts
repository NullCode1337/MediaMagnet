import type { Transport } from "@mediamagnet/api";

let current: Transport | null = null;

/** Called once by the shell entry point before the UI mounts. */
export function bindTransport(next: Transport) {
  current = next;
}

/** Active transport bridge shared across desktop and browser UI. */
export const transport: Transport = new Proxy({} as Transport, {
  get(_target, key) {
    if (!current) throw new Error("transport used before bindTransport()");
    const value = Reflect.get(current, key) as unknown;
    return typeof value === "function" ? value.bind(current) : value;
  },
});
