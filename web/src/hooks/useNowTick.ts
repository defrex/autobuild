import { useEffect, useState } from "react";

/**
 * Returns a ticking timestamp (ms) updated once per second ONLY while `active`
 * is true, so all live elapsed badges share one lightweight timer.
 */
export function useNowTick(active: boolean, intervalMs = 1000): number {
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    if (!active) {
      return;
    }
    setNow(Date.now());
    const id = window.setInterval(() => {
      setNow(Date.now());
    }, intervalMs);
    return () => {
      window.clearInterval(id);
    };
  }, [active, intervalMs]);

  return now;
}
