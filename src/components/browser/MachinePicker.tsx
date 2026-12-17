/** Machine selection lives outside the pane clip, with a focused listbox. */
import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import type { BrowserPeer } from "../../types/browser";
import { LOCAL_TARGET } from "../../types/browser";

export interface MachinePickerProps {
  paneId: "left" | "right";
  viewHidden?: boolean;
  machines: BrowserPeer[];
  target: string;
  userFor: (host: string) => string | null;
  onPick: (host: string) => void;
  onChangeUser: (host: string) => void;
}

export function MachinePicker({ paneId, viewHidden = false, machines, target, userFor, onPick, onChangeUser }: MachinePickerProps) {
  const [open, setOpen] = useState(false);
  const [highlight, setHighlight] = useState(target);
  const [position, setPosition] = useState({ top: 0, left: 0, width: 220, maxHeight: 320 });
  const triggerRef = useRef<HTMLButtonElement>(null);
  const popoverRef = useRef<HTMLDivElement>(null);
  const menuRef = useRef<HTMLUListElement>(null);
  const listId = useId();
  const triggerId = useId();
  useEffect(() => {
    if (viewHidden) setOpen(false);
  }, [viewHidden]);
  const current = machines.find((machine) => machine.host === target);
  const savedUser = target === LOCAL_TARGET ? null : userFor(target);
  const cursor = Math.max(0, machines.findIndex((machine) => machine.host === highlight));
  const optionId = (index: number) => `${listId}-option-${index}`;

  const close = useCallback(() => {
    setOpen(false);
    triggerRef.current?.focus();
  }, []);

  const show = () => {
    setHighlight(machines.some((machine) => machine.host === target) ? target : machines[0]?.host ?? "");
    setOpen(true);
  };

  useLayoutEffect(() => {
    if (!open) return;
    const place = () => {
      const anchor = triggerRef.current?.getBoundingClientRect();
      const popover = popoverRef.current;
      if (!anchor || !popover) return;
      const margin = 8;
      const gap = 4;
      const width = Math.min(320, Math.max(220, anchor.width), window.innerWidth - margin * 2);
      const below = Math.max(0, window.innerHeight - anchor.bottom - gap - margin);
      const above = Math.max(0, anchor.top - gap - margin);
      // Measure natural content as well as the scrollport so short menus
      // needn't flip merely because the maximum menu height wouldn't fit.
      const action = popover.querySelector<HTMLElement>('.machine-item-action');
      const desired = Math.min(320, (menuRef.current?.scrollHeight ?? 0) + (action?.offsetHeight ?? 0) + 10);
      const flip = below < desired && above > below;
      const maxHeight = Math.min(320, flip ? above : below);
      const height = Math.min(desired, maxHeight);
      setPosition({
        left: Math.max(margin, Math.min(anchor.left, window.innerWidth - width - margin)),
        top: flip ? Math.max(margin, anchor.top - gap - height) : Math.min(anchor.bottom + gap, window.innerHeight - height - margin),
        width,
        maxHeight,
      });
    };
    place();
    const observer = typeof ResizeObserver === "undefined" ? null : new ResizeObserver(place);
    if (triggerRef.current) observer?.observe(triggerRef.current);
    window.addEventListener("resize", place);
    window.addEventListener("scroll", place, true);
    return () => {
      observer?.disconnect();
      window.removeEventListener("resize", place);
      window.removeEventListener("scroll", place, true);
    };
  }, [open, machines.length, target]);

  useEffect(() => {
    if (!open) return;
    menuRef.current?.focus();
    const onDown = (event: MouseEvent) => {
      const node = event.target as Node;
      if (!triggerRef.current?.contains(node) && !popoverRef.current?.contains(node)) setOpen(false);
    };
    const onFocus = (event: FocusEvent) => {
      const node = event.target as Node;
      if (!popoverRef.current?.contains(node) && !triggerRef.current?.contains(node)) setOpen(false);
    };
    document.addEventListener("mousedown", onDown);
    document.addEventListener("focusin", onFocus);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("focusin", onFocus);
    };
  }, [open]);

  useEffect(() => {
    if (open && !machines.some((machine) => machine.host === highlight)) {
      setHighlight(machines[0]?.host ?? "");
    }
  }, [open, machines, highlight]);

  useEffect(() => {
    if (open) menuRef.current?.children[cursor]?.scrollIntoView({ block: "nearest" });
  }, [open, cursor]);

  const choose = (host: string) => {
    close();
    if (host !== target) onPick(host);
  };

  const handleListKey = (event: React.KeyboardEvent) => {
    event.stopPropagation();
    const moveTo = (nextIdx: number) => {
      const clamped = Math.max(0, Math.min(nextIdx, machines.length - 1));
      setHighlight(machines[clamped]?.host ?? "");
      menuRef.current?.children[clamped]?.scrollIntoView({ block: "nearest" });
    };
    if (event.key === "Escape") {
      event.preventDefault();
      close();
    } else if (event.key === "ArrowDown" || event.key === "j") {
      event.preventDefault();
      moveTo(cursor + 1);
    } else if (event.key === "ArrowUp" || event.key === "k") {
      event.preventDefault();
      moveTo(cursor - 1);
    } else if (event.key === "Home" || event.key === "End") {
      event.preventDefault();
      moveTo(event.key === "Home" ? 0 : machines.length - 1);
    } else if (event.key === "Enter" || event.key === " " || event.key === "l") {
      event.preventDefault();
      if (machines[cursor]) choose(machines[cursor].host);
    } else if (event.key === "Tab" && (event.shiftKey || target === LOCAL_TARGET)) {
      // Portals sit after the app in DOM order: resume from the trigger so
      // native Tab reaches the pane header, rather than the browser chrome.
      close();
    }
  };

  const label = current ? current.host === LOCAL_TARGET ? "This computer" : current.name || current.host : target;

  return (
    <div className="machine-picker">
      <button
        ref={triggerRef}
        id={triggerId}
        type="button"
        className="machine-picker-button"
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-controls={listId}
        onKeyDown={(event) => {
          if (event.key === "ArrowDown" || event.key === "ArrowUp") {
            event.preventDefault();
            show();
          }
        }}
        onClick={() => open ? close() : show()}
        title={savedUser ? `${label} (${savedUser})` : label}
      >
        <span className={`machine-dot ${target === LOCAL_TARGET || current?.online ? "online" : "offline"}`} aria-hidden="true" />
        <span className="machine-label">{label}</span>
        {savedUser && <span className="machine-user">{savedUser}@</span>}
        <span className="machine-caret" aria-hidden="true">▾</span>
      </button>
      {open && createPortal(
        <div
          ref={popoverRef}
          className="machine-popover"
          data-pane-id={paneId}
          style={position}
          onKeyDown={(event) => {
            event.stopPropagation();
            if (event.key === "Escape") {
              event.preventDefault();
              close();
            }
          }}
        >
          <ul
            className="machine-menu"
            data-pane-id={paneId}
            id={listId}
            role="listbox"
            aria-label="Choose machine"
            aria-activedescendant={machines.length ? optionId(cursor) : undefined}
            tabIndex={0}
            ref={menuRef}
            onKeyDown={handleListKey}
          >
            {machines.map((machine, index) => {
              const user = machine.host === LOCAL_TARGET ? null : userFor(machine.host);
              return (
                <li
                  id={optionId(index)}
                  key={machine.host}
                  role="option"
                  aria-selected={machine.host === target}
                  className={`machine-item ${index === cursor ? "cursor" : ""}`}
                  onMouseEnter={() => setHighlight(machine.host)}
                  onClick={() => choose(machine.host)}
                >
                  <span className={`machine-dot ${machine.online || machine.host === LOCAL_TARGET ? "online" : "offline"}`} aria-hidden="true" />
                  <span className="machine-name">{machine.host === LOCAL_TARGET ? "This computer" : machine.name || machine.host}</span>
                  {machine.os && <span className="machine-os">{machine.os}</span>}
                  {machine.tailscaleSsh && machine.host !== LOCAL_TARGET && <span className="machine-badge" title="Tailscale SSH capability hint">ssh</span>}
                  {user && <span className="machine-user">{user}</span>}
                </li>
              );
            })}
          </ul>
          {target !== LOCAL_TARGET && (
            <button
              type="button"
              className="machine-item machine-item-action"
              onKeyDown={(event) => {
                if (event.key === "Tab" && !event.shiftKey) close();
              }}
              onClick={() => {
                close();
                onChangeUser(target);
              }}
            >Change user…</button>
          )}
        </div>, document.body,
      )}
    </div>
  );
}
