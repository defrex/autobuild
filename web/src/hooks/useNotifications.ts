import { useCallback, useEffect, useRef, useState } from "react";
import type { Message } from "../api/types";

const STORAGE_KEY = "ab_notifications_enabled";

export type NotificationPermissionState =
  | "default"
  | "granted"
  | "denied"
  | "unsupported";

export interface UseNotificationsResult {
  supported: boolean;
  permission: NotificationPermissionState;
  enabled: boolean;
  toggle: () => Promise<void>;
  notifyIfNeeded: (
    msg: Message,
    onSelectChannel: (channelId: string) => void,
  ) => void;
}

function getNotificationApi(): typeof Notification | null {
  if (typeof window === "undefined") {
    return null;
  }
  const ctor = (window as unknown as { Notification?: typeof Notification })
    .Notification;
  return typeof ctor === "function" ? ctor : null;
}

function readStoredEnabled(): boolean {
  try {
    return window.localStorage.getItem(STORAGE_KEY) === "true";
  } catch {
    return false;
  }
}

function writeStoredEnabled(value: boolean): void {
  try {
    window.localStorage.setItem(STORAGE_KEY, value ? "true" : "false");
  } catch {
    // Ignore storage failures (e.g. private mode).
  }
}

function currentPermission(api: typeof Notification | null): NotificationPermissionState {
  if (!api) {
    return "unsupported";
  }
  const perm = api.permission;
  if (perm === "granted" || perm === "denied" || perm === "default") {
    return perm;
  }
  return "default";
}

export function useNotifications(): UseNotificationsResult {
  const api = getNotificationApi();
  const supported = api !== null;

  const [permission, setPermission] = useState<NotificationPermissionState>(() =>
    currentPermission(api),
  );
  const [enabled, setEnabled] = useState<boolean>(() =>
    supported ? readStoredEnabled() : false,
  );

  const enabledRef = useRef(enabled);
  enabledRef.current = enabled;

  const windowFocusedRef = useRef<boolean>(
    typeof document !== "undefined" && typeof document.hasFocus === "function"
      ? document.hasFocus()
      : true,
  );

  useEffect(() => {
    const onFocus = () => {
      windowFocusedRef.current = true;
    };
    const onBlur = () => {
      windowFocusedRef.current = false;
    };
    window.addEventListener("focus", onFocus);
    window.addEventListener("blur", onBlur);
    return () => {
      window.removeEventListener("focus", onFocus);
      window.removeEventListener("blur", onBlur);
    };
  }, []);

  const toggle = useCallback(async () => {
    const currentApi = getNotificationApi();
    if (!currentApi) {
      setPermission("unsupported");
      setEnabled(false);
      return;
    }

    if (enabledRef.current) {
      setEnabled(false);
      writeStoredEnabled(false);
      return;
    }

    const perm = currentPermission(currentApi);
    if (perm === "granted") {
      setPermission("granted");
      setEnabled(true);
      writeStoredEnabled(true);
      return;
    }
    if (perm === "denied") {
      setPermission("denied");
      setEnabled(false);
      writeStoredEnabled(false);
      return;
    }

    try {
      const requested = await currentApi.requestPermission();
      setPermission(requested);
      if (requested === "granted") {
        setEnabled(true);
        writeStoredEnabled(true);
      } else {
        setEnabled(false);
        writeStoredEnabled(false);
      }
    } catch {
      setPermission(currentPermission(currentApi));
      setEnabled(false);
      writeStoredEnabled(false);
    }
  }, []);

  const notifyIfNeeded = useCallback(
    (msg: Message, onSelectChannel: (channelId: string) => void) => {
      const currentApi = getNotificationApi();
      if (!currentApi || !enabledRef.current) {
        return;
      }
      if (currentPermission(currentApi) !== "granted") {
        setPermission(currentPermission(currentApi));
        return;
      }

      const isHidden = typeof document !== "undefined" ? document.hidden : false;
      const isFocused = windowFocusedRef.current;
      // Fire for BOTH hidden tabs AND unfocused visible windows.
      if (!isHidden && isFocused) {
        return;
      }

      if (msg.author === "user") {
        return;
      }

      const isEscalation = msg.channel_id === "escalations";
      const mentionsUser = Array.isArray(msg.mentions) && msg.mentions.includes("user");
      if (!isEscalation && !mentionsUser) {
        return;
      }

      const title = isEscalation
        ? `Escalation from ${msg.author} (#escalations)`
        : `${msg.author} mentioned @user in #${msg.channel_id}`;
      const preview =
        msg.body.length > 160 ? `${msg.body.slice(0, 157)}...` : msg.body;

      try {
        const notification = new currentApi(title, {
          body: preview,
          tag: `ab-msg-${msg.id}`,
        });
        notification.onclick = () => {
          try {
            window.focus();
          } catch {
            // Ignore focus restrictions.
          }
          onSelectChannel(msg.channel_id);
          notification.close();
        };
      } catch {
        // Ignore runtime Notification constructor errors in restricted browsers.
      }
    },
    [],
  );

  return {
    supported,
    permission,
    enabled: supported && enabled && permission === "granted",
    toggle,
    notifyIfNeeded,
  };
}
