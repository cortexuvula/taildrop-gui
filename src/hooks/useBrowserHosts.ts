/**
 * Browser host registry: peers + per-host accounts + last-remote selection.
 *
 * Peers refresh on an interval (same 10 s cadence as the Taildrop pane's
 * usePeers); config is persisted by the Rust ConfigStore (atomic writes),
 * so this hook only reads/writes through the browser_config /
 * browser_set_user / browser_set_last commands — never localStorage.
 */
import { useCallback, useEffect, useRef, useState } from "react";
import type { BrowserConfig, BrowserPeer } from "../types/browser";
import { LOCAL_TARGET } from "../types/browser";
import * as api from "../lib/browser/api";
import { toBrowserError } from "../lib/browser/guards";
import { logger } from "../lib/logger";

const PEER_REFRESH_MS = 10_000;

/** Synthetic "This computer" row for the machine picker. */
export const LOCAL_MACHINE: BrowserPeer = {
  host: LOCAL_TARGET,
  name: "This computer",
  dns: "",
  ip: "",
  os: "",
  online: true,
  user: "",
  tailscaleSsh: false,
  browsable: true,
  isSelf: true,
};

export function useBrowserHosts() {
  const [peers, setPeers] = useState<BrowserPeer[]>([]);
  const [config, setConfig] = useState<BrowserConfig>({ hosts: {}, last: "" });
  const [loading, setLoading] = useState(true);
  const [discoveryError, setDiscoveryError] = useState<string | null>(null);
  const [configError, setConfigError] = useState<string | null>(null);
  const refreshSeq = useRef(0);
  const inFlight = useRef(false);
  const queuedPeriodic = useRef(false);
  const configVersion = useRef(0);
  const pendingMutations = useRef(0);
  const mounted = useRef(true);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      queuedPeriodic.current = false;
      ++refreshSeq.current;
    };
  }, []);

  const runRefresh = useCallback(async (mode: "explicit" | "periodic") => {
    // Holistic Finding #22: periodic ticks never supersede an in-flight
    // refresh (preventing starvation under slow discovery); at most one
    // follow-up tick is coalesced after the current run completes.
    if (mode === "periodic" && inFlight.current) {
      queuedPeriodic.current = true;
      return;
    }
    inFlight.current = true;
    const seq = ++refreshSeq.current;
    const version = configVersion.current;
    try {
      // A slow or failed config read must never hide a successful discovery.
      await Promise.all([
        api.browserPeers().then((peers) => {
          if (!mounted.current || seq !== refreshSeq.current) return;
          setPeers(peers);
          setDiscoveryError(null);
        }).catch((e) => {
          if (mounted.current && seq === refreshSeq.current) setDiscoveryError(toBrowserError(e).message);
        }),
        api.browserConfig().then((config) => {
          if (!mounted.current || seq !== refreshSeq.current ||
              version !== configVersion.current || pendingMutations.current > 0) return;
          setConfig(config);
          setConfigError(null);
        }).catch((e) => {
          if (mounted.current && seq === refreshSeq.current && version === configVersion.current) {
            setConfigError(toBrowserError(e).message);
          }
        }),
      ]);
      if (mounted.current && seq === refreshSeq.current) setLoading(false);
    } finally {
      if (seq === refreshSeq.current) {
        inFlight.current = false;
        if (mounted.current && queuedPeriodic.current) {
          queuedPeriodic.current = false;
          void runRefresh("periodic");
        }
      }
    }
  }, []);

  const refresh = useCallback(() => runRefresh("explicit"), [runRefresh]);

  useEffect(() => {
    void runRefresh("explicit");
    const id = window.setInterval(() => void runRefresh("periodic"), PEER_REFRESH_MS);
    return () => window.clearInterval(id);
  }, [runRefresh]);

  /** Machine-picker list: local first, then browsable peers (phones/TVs are
   *  Taildrop-only and stay out of the browser — BrowserPeer.browsable). */
  const machines = useCallback((): BrowserPeer[] => {
    return [LOCAL_MACHINE, ...peers.filter((p) => p.browsable && !p.isSelf)];
  }, [peers]);

  const peerFor = useCallback(
    (host: string): BrowserPeer | undefined => peers.find((p) => p.host === host),
    [peers],
  );

  /** Saved account for a host (null = unset; the server resolves the default
   *  and the listing PINS the result in loadedUser). */
  const userFor = useCallback(
    (host: string): string | null => {
      if (host === LOCAL_TARGET) return null;
      const u = config.hosts[host]?.user;
      return u ?? null;
    },
    [config],
  );

  const setUser = useCallback(
    async (host: string, user: string | null) => {
      ++configVersion.current;
      ++pendingMutations.current;
      try {
        await api.browserSetUser(host, user);
        if (!mounted.current) return;
        setConfig((prev) => {
          const hosts = { ...prev.hosts };
          if (user === null) delete hosts[host];
          else hosts[host] = { user };
          return { ...prev, hosts };
        });
        setConfigError(null);
      } catch (e) {
        logger.warn("useBrowserHosts", "setUser failed:", toBrowserError(e).message);
        throw toBrowserError(e);
      } finally {
        ++configVersion.current;
        --pendingMutations.current;
      }
    },
    [],
  );

  const setLast = useCallback(async (host: string) => {
    ++configVersion.current;
    ++pendingMutations.current;
    try {
      await api.browserSetLast(host);
      if (mounted.current) setConfig((prev) => ({ ...prev, last: host }));
    } catch (e) {
      logger.debug("useBrowserHosts", "setLast failed:", e);
    } finally {
      ++configVersion.current;
      --pendingMutations.current;
    }
  }, []);

  return {
    peers,
    machines,
    peerFor,
    config,
    userFor,
    setUser,
    setLast,
    loading,
    error: discoveryError ?? configError,
    discoveryError,
    refresh,
  };
}

export type BrowserHosts = ReturnType<typeof useBrowserHosts>;
