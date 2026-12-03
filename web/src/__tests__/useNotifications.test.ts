import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Message } from "../api/types";
import { useNotifications } from "../hooks/useNotifications";

function makeMsg(overrides: Partial<Message> = {}): Message {
  return {
    id: 1,
    channel_id: "escalations",
    thread_id: null,
    author: "lead:alpha",
    body: "Need input @user",
    mentions: ["user"],
    attachments: [],
    created_at: "2026-01-01T00:00:00Z",
    ...overrides,
  };
}

class MockNotification {
  static permission: NotificationPermission = "default";
  static requestPermission = vi.fn(async () => MockNotification.permission);
  static created: Array<{ title: string; options?: NotificationOptions }> = [];
  onclick: (() => void) | null = null;
  close = vi.fn();

  constructor(title: string, options?: NotificationOptions) {
    MockNotification.created.push({ title, options });
  }
}

describe("useNotifications", () => {
  const originalNotification = (window as unknown as { Notification?: unknown })
    .Notification;

  beforeEach(() => {
    const store = new Map<string, string>();
    vi.stubGlobal("localStorage", {
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, val: string) => {
        store.set(key, String(val));
      },
      removeItem: (key: string) => {
        store.delete(key);
      },
      clear: () => {
        store.clear();
      },
    });
    MockNotification.created = [];
    MockNotification.permission = "granted";
    MockNotification.requestPermission = vi.fn(
      async () => MockNotification.permission,
    );
    (window as unknown as { Notification: unknown }).Notification =
      MockNotification;

    Object.defineProperty(document, "hidden", {
      configurable: true,
      value: false,
    });
    vi.spyOn(document, "hasFocus").mockReturnValue(true);
  });

  afterEach(() => {
    (window as unknown as { Notification: unknown }).Notification =
      originalNotification;
    vi.restoreAllMocks();
  });

  it("fires when tab is hidden OR when tab is visible but window is unfocused, and suppresses when focused or authored by user", async () => {
    const { result } = renderHook(() => useNotifications());

    await act(async () => {
      await result.current.toggle();
    });
    expect(result.current.enabled).toBe(true);

    // 1. Focused & visible -> suppressed.
    act(() => {
      result.current.notifyIfNeeded(makeMsg(), () => {});
    });
    expect(MockNotification.created).toHaveLength(0);

    // 2. Visible tab (`document.hidden === false`), unfocused window (`blur`) -> fires!
    act(() => {
      window.dispatchEvent(new Event("blur"));
      result.current.notifyIfNeeded(makeMsg({ id: 2 }), () => {});
    });
    expect(MockNotification.created).toHaveLength(1);
    expect(MockNotification.created[0].title).toContain("#escalations");

    // 3. Authored by `user` -> suppressed even when unfocused.
    act(() => {
      result.current.notifyIfNeeded(
        makeMsg({ id: 3, author: "user" }),
        () => {},
      );
    });
    expect(MockNotification.created).toHaveLength(1);

    // 4. Focused window but `document.hidden === true` -> fires for @user mention in any channel!
    Object.defineProperty(document, "hidden", {
      configurable: true,
      value: true,
    });
    act(() => {
      window.dispatchEvent(new Event("focus"));
      result.current.notifyIfNeeded(
        makeMsg({
          id: 4,
          channel_id: "build-alpha",
          mentions: ["user"],
        }),
        () => {},
      );
    });
    expect(MockNotification.created).toHaveLength(2);
    expect(MockNotification.created[1].title).toContain("#build-alpha");
  });

  it("handles permission=denied and missing Notification API cleanly without throwing", async () => {
    MockNotification.permission = "denied";
    const deniedHook = renderHook(() => useNotifications());
    await act(async () => {
      await deniedHook.result.current.toggle();
    });
    expect(deniedHook.result.current.permission).toBe("denied");
    expect(deniedHook.result.current.enabled).toBe(false);
    act(() => {
      window.dispatchEvent(new Event("blur"));
      deniedHook.result.current.notifyIfNeeded(makeMsg(), () => {});
    });
    expect(MockNotification.created).toHaveLength(0);
    deniedHook.unmount();

    // Unsupported browser (Notification undefined)
    (window as unknown as { Notification?: unknown }).Notification = undefined;
    const unsupportedHook = renderHook(() => useNotifications());
    expect(unsupportedHook.result.current.supported).toBe(false);
    expect(unsupportedHook.result.current.permission).toBe("unsupported");
    await act(async () => {
      await unsupportedHook.result.current.toggle();
    });
    expect(unsupportedHook.result.current.enabled).toBe(false);
    expect(() =>
      unsupportedHook.result.current.notifyIfNeeded(makeMsg(), () => {}),
    ).not.toThrow();
    unsupportedHook.unmount();
  });
});
