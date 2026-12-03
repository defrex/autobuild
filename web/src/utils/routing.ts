export type AppRoute =
  | { view: "overview" }
  | {
      view: "channel";
      channelId: string;
      buildSlug?: string;
      openBuildPanel: boolean;
    };

function safeDecode(segment: string): string {
  try {
    return decodeURIComponent(segment);
  } catch {
    return segment;
  }
}

export function parseRoute(pathname: string): AppRoute {
  const cleaned = pathname.replace(/\/+$/, "") || "/";
  if (cleaned === "/" || cleaned === "/overview") {
    return { view: "overview" };
  }

  const buildMatch = /^\/builds\/([^/]+)$/.exec(cleaned);
  if (buildMatch) {
    const slug = safeDecode(buildMatch[1]);
    if (slug.length > 0) {
      return {
        view: "channel",
        channelId: `build-${slug}`,
        buildSlug: slug,
        openBuildPanel: true,
      };
    }
  }

  const channelMatch = /^\/channels\/([^/]+)$/.exec(cleaned);
  if (channelMatch) {
    const channelId = safeDecode(channelMatch[1]).replace(/^#/, "");
    if (channelId.length > 0) {
      const buildSlug = channelId.startsWith("build-")
        ? channelId.slice("build-".length)
        : undefined;
      return {
        view: "channel",
        channelId,
        buildSlug,
        openBuildPanel: false,
      };
    }
  }

  return { view: "overview" };
}

export function routeToPath(route: AppRoute): string {
  if (route.view === "overview") {
    return "/";
  }
  if (route.openBuildPanel && route.buildSlug) {
    return `/builds/${encodeURIComponent(route.buildSlug)}`;
  }
  return `/channels/${encodeURIComponent(route.channelId)}`;
}

export function buildSlugFromChannelId(channelId: string): string | null {
  if (channelId.startsWith("build-") && channelId.length > "build-".length) {
    return channelId.slice("build-".length);
  }
  return null;
}
