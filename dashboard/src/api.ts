import { useCallback, useEffect, useRef, useState } from "react";
import type { RunEvent } from "./types";

const KEY = "router-token";

/** Takes the token out of the address, so it is not kept in the history. */
export function adoptToken(): void {
  const token = /^#token=([0-9a-f]+)$/.exec(location.hash)?.[1];
  if (token) {
    sessionStorage.setItem(KEY, token);
    history.replaceState(null, "", `${location.pathname}#/`);
  }
}

export const hasToken = () => sessionStorage.getItem(KEY) !== null;

export async function api<T>(path: string, method = "GET", body?: unknown): Promise<T> {
  const response = await fetch(`/api${path}`, {
    method,
    headers: {
      authorization: `Bearer ${sessionStorage.getItem(KEY) ?? ""}`,
      ...(body === undefined ? {} : { "content-type": "application/json" }),
    },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
  const data = await response.json().catch(() => null);
  if (!response.ok) throw new Error(data?.error ?? `The server answered with status ${response.status}`);
  return data as T;
}

export interface Resource<T> { data: T | undefined; error: string | undefined; reload: () => void }

/** Loads a resource, keeping the previous data on screen while reloading. */
export function useResource<T>(path: string | null): Resource<T> {
  const [state, setState] = useState<{ path: string | null; data?: T; error?: string }>({ path });
  const [version, setVersion] = useState(0);
  useEffect(() => {
    if (path === null) return;
    let current = true;
    api<T>(path).then(
      (data) => current && setState({ path, data }),
      (error: Error) => current && setState((old) => ({ ...(old.path === path ? old : {}), path, error: error.message })),
    );
    return () => void (current = false);
  }, [path, version]);
  const reload = useCallback(() => setVersion((v) => v + 1), []);
  const mine = state.path === path;
  return { data: mine ? state.data : undefined, error: mine ? state.error : undefined, reload };
}

/**
 * Delivers events in batches, reconnecting without gaps. With a run id, its
 * whole history is delivered first; otherwise only new events are.
 */
export function useEvents(run: string | undefined, deliver: (events: RunEvent[]) => void): boolean {
  const [connected, setConnected] = useState(false);
  const receiver = useRef(deliver);
  receiver.current = deliver;
  useEffect(() => {
    let socket: WebSocket | undefined;
    let retry: ReturnType<typeof setTimeout> | undefined;
    let flush: ReturnType<typeof setTimeout> | undefined;
    let batch: RunEvent[] = [];
    let cursor: number | undefined = run ? 0 : undefined;
    let stopped = false;
    const connect = () => {
      const query = new URLSearchParams();
      if (cursor !== undefined) query.set("after", String(cursor));
      if (run) query.set("run", run);
      socket = new WebSocket(`ws://${location.host}/api/events?${query}`, ["router.v1", `token.${sessionStorage.getItem(KEY)}`]);
      socket.onopen = () => setConnected(true);
      socket.onmessage = (message) => {
        const event = JSON.parse(message.data as string) as RunEvent;
        cursor = event.id;
        batch.push(event);
        flush ??= setTimeout(() => {
          flush = undefined;
          const ready = batch;
          batch = [];
          receiver.current(ready);
        }, 80);
      };
      socket.onclose = () => {
        setConnected(false);
        if (!stopped) retry = setTimeout(connect, 1500);
      };
    };
    connect();
    return () => {
      stopped = true;
      clearTimeout(retry);
      clearTimeout(flush);
      socket?.close();
    };
  }, [run]);
  return connected;
}
