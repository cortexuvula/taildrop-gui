import { useState, useEffect, useCallback, useMemo, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { Peer, AppSettings } from "../types";
import { toErrorMsg } from "../lib/toErrorMsg";
import { sanitizePeers } from "../lib/guards";

export interface UsePeersResult {
  peers: Peer[];
  loading: boolean;
  error: string | null;
  visiblePeers: Peer[];
}

/**
 * Fetches and polls the Tailscale peer list (every 10s) and derives the
 * visible-peers view based on settings (hidden nodes, offline filter, exit
 * nodes from other tailnets).
 */
export function usePeers(settings: AppSettings): UsePeersResult {
  const [peers, setPeers] = useState<Peer[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  // Lifecycle guard: a slow in-flight status call must not setState after
  // unmount (React 18+ tolerates it, but concurrent tearing is free to avoid).
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      ++requestSeqRef.current;
      clearTimeout(deadlineRef.current);
    };
  }, []);

  const requestSeqRef = useRef(0);
  const inFlightRef = useRef<Promise<void> | null>(null);
  const followUpRef = useRef(false);
  const deadlineRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const refreshPeers = useCallback((supersede = true): Promise<void> => {
    // A periodic tick requests another poll without invalidating the current
    // response. Otherwise every response taking 10–15s would be discarded.
    if (supersede || !inFlightRef.current) ++requestSeqRef.current;
    if (inFlightRef.current) {
      followUpRef.current = true;
      return inFlightRef.current;
    }
    const request = Promise.resolve().then(async () => {
      do {
        followUpRef.current = false;
        const seq = requestSeqRef.current;
        try {
          const result = await Promise.race([
            invoke<unknown>("get_tailscale_status"),
            new Promise<never>((_, reject) => {
              deadlineRef.current = setTimeout(() => reject(new Error("Peer discovery timed out. Checking again shortly.")), 15000);
            }),
          ]);
          if (!mountedRef.current) return;
          if (seq === requestSeqRef.current) {
            setPeers(sanitizePeers(result));
            setError(null);
          }
        } catch (e) {
          if (mountedRef.current && seq === requestSeqRef.current) setError(toErrorMsg(e));
        } finally {
          clearTimeout(deadlineRef.current);
          if (mountedRef.current && seq === requestSeqRef.current) setLoading(false);
        }
      } while (followUpRef.current && mountedRef.current);
    }).finally(() => { inFlightRef.current = null; });
    inFlightRef.current = request;
    return request;
  }, []);

  // Poll peers every 10s.
  useEffect(() => {
    refreshPeers();
    const peerInterval = setInterval(() => void refreshPeers(false), 10000);
    return () => clearInterval(peerInterval);
  }, [refreshPeers]);

  // Immediate refresh on window visibility/focus change (covers both
  // minimize/un-minimize via visibilitychange and occlusion via Tauri focus).
  useEffect(() => {
    let disposed = false;
    const handleVisible = () => {
      if (!document.hidden) refreshPeers();
    };
    document.addEventListener("visibilitychange", handleVisible);

    let unlistenFocus: (() => void) | undefined;
    getCurrentWindow()
      .onFocusChanged(({ payload: focused }: { payload: boolean }) => {
        if (focused && !disposed) void refreshPeers();
      })
      .then((fn: () => void) => {
        if (disposed) fn();
        else unlistenFocus = fn;
      })
      .catch(() => {});

    return () => {
      disposed = true;
      document.removeEventListener("visibilitychange", handleVisible);
      unlistenFocus?.();
    };
  }, [refreshPeers]);

  // Detect own tailnet domain from self node (normalized with leading dot so
  // unrelated tailnets sharing a suffix, e.g. `mycorp.ts.net`, don't match).
  const normalizeDns = (dns: string) => dns.replace(/\.+$/, "").toLowerCase();
  const selfNode = peers.find((p) => p.is_self);
  const selfDns = selfNode ? normalizeDns(selfNode.dns_name) : "";
  const dotIdx = selfDns.indexOf(".");
  const tailnetSuffix =
    dotIdx >= 0 && dotIdx < selfDns.length - 1 ? selfDns.slice(dotIdx) : null;

  // Visible peers: exclude self + hidden + optionally offline.
  // Exit nodes (Mullvad, etc.) from other tailnets hidden unless toggle is on.
  // Non-exit shared peers from other tailnets always visible.
  const visiblePeers = useMemo(
    () =>
      peers.filter(
        (p) =>
          !p.is_self &&
          !settings.hiddenNodes.includes(p.id) &&
          (settings.showOfflineNodes || p.online) &&
          (!tailnetSuffix ||
            normalizeDns(p.dns_name).endsWith(tailnetSuffix) ||
            !p.is_exit_node ||
            settings.showExitNodes),
      ),
    [peers, settings.hiddenNodes, settings.showOfflineNodes, settings.showExitNodes, tailnetSuffix],
  );

  return { peers, loading, error, visiblePeers };
}
