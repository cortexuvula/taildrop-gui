import { useRef, useState } from "react";
import type { Peer } from "../types";

interface SidebarProps {
  peers: Peer[];
  totalPeerCount: number;
  selectedPeer: Peer | null;
  onSelectPeer: (peer: Peer) => void;
  incomingCount: number;
  onShowSettings: () => void;
  /** Debug panel is dev-only (release builds retain no debug logs to show),
   * so this is omitted outside development. */
  onShowDebug?: () => void;
}

function getOsIcon(os: string): string {
  const lower = os.toLowerCase();
  if (lower.includes("windows")) return "🪟";
  if (lower.includes("macos") || lower.includes("darwin") || lower.includes("ios")) return "🍎";
  if (lower.includes("linux")) return "🐧";
  if (lower.includes("android")) return "🤖";
  return "💻";
}

export function Sidebar({
  peers,
  totalPeerCount,
  selectedPeer,
  onSelectPeer,
  incomingCount,
  onShowSettings,
  onShowDebug,
}: SidebarProps) {
  const [search, setSearch] = useState("");
  const searchRef = useRef<HTMLInputElement>(null);
  const clearSearch = () => {
    setSearch("");
    searchRef.current?.focus();
  };

  const filtered = search
    ? peers.filter((p) => {
        const q = search.toLowerCase();
        return (
          p.display_name.toLowerCase().includes(q) ||
          p.hostname.toLowerCase().includes(q) ||
          p.ips.some((ip) => ip.includes(q))
        );
      })
    : peers;

  const allOnlineCount = peers.filter((p) => p.online).length;
  const allOfflineCount = peers.filter((p) => !p.online).length;
  const onlinePeers = filtered.filter((p) => p.online);
  const offlinePeers = filtered.filter((p) => !p.online);

  return (
    <div className="sidebar">
      <div className="sidebar-header">
        <h2>Nodes</h2>
        <div className="sidebar-actions">
          {onShowDebug && (
            <button className="icon-btn" onClick={onShowDebug} title="Debug" aria-label="Open debug panel">
              🔍
            </button>
          )}
          <button className="icon-btn" onClick={onShowSettings} title="Settings" aria-label="Open settings">
            ⚙
          </button>
        </div>
      </div>

      {incomingCount > 0 && (
        <div className="sidebar-incoming-count" aria-label={`${incomingCount} incoming ${incomingCount === 1 ? "file" : "files"}`}>
          <span className="section-label">Incoming</span>
          <span className="badge">{incomingCount}</span>
        </div>
      )}

      <div className="sidebar-search">
        <div className="search-wrap">
          <input
            ref={searchRef}
            type="text"
            className="search-input"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder="Search nodes..."
            aria-label="Search nodes"
          />
          {search && (
            <button className="search-clear" onClick={clearSearch} aria-label="Clear search">
              ✕
            </button>
          )}
        </div>
      </div>

      <div className="peer-list">
        {onlinePeers.length > 0 && (
          <div className="peer-group">
            <div className="peer-group-label">
              Online ({search ? `${onlinePeers.length} of ${allOnlineCount}` : onlinePeers.length})
            </div>
            {onlinePeers.map((peer) => (
              <button
                key={`${peer.public_key}:${peer.id}`}
                className={`peer-card ${selectedPeer?.id === peer.id ? "selected" : ""}`}
                onClick={() => onSelectPeer(peer)}
                aria-pressed={selectedPeer?.id === peer.id}
                title={peer.display_name}
              >
                <span className="status-dot online" />
                <span className="peer-os">{getOsIcon(peer.os)}</span>
                <div className="peer-info">
                  <div className="peer-name">{peer.display_name}</div>
                  <div className="peer-ip">{peer.ips[0] || peer.dns_name}</div>
                </div>
              </button>
            ))}
          </div>
        )}

        {offlinePeers.length > 0 && (
          <div className="peer-group">
            <div className="peer-group-label">
              Offline ({search ? `${offlinePeers.length} of ${allOfflineCount}` : offlinePeers.length})
            </div>
            {offlinePeers.map((peer) => (
              <button
                key={`${peer.public_key}:${peer.id}`}
                className={`peer-card offline ${selectedPeer?.id === peer.id ? "selected" : ""}`}
                onClick={() => onSelectPeer(peer)}
                aria-pressed={selectedPeer?.id === peer.id}
                title={peer.display_name}
              >
                <span className="status-dot" />
                <span className="peer-os">{getOsIcon(peer.os)}</span>
                <div className="peer-info">
                  <div className="peer-name">{peer.display_name}</div>
                  <div className="peer-ip">{peer.ips[0] || peer.dns_name}</div>
                </div>
              </button>
            ))}
          </div>
        )}

        {peers.length === 0 && !search && (
          <div className="empty-state">
            {totalPeerCount > 0
              ? "All nodes are hidden or offline. Check Settings."
              : "No nodes found. Is Tailscale running?"}
          </div>
        )}

        {search && filtered.length === 0 && (
          <div className="empty-state">
            <div>No devices match "{search}"</div>
            <button className="search-clear-inline" onClick={clearSearch}>Clear search</button>
          </div>
        )}
      </div>
    </div>
  );
}
