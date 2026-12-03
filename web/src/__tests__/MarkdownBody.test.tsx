import { describe, expect, it } from "vitest";
import { render } from "@testing-library/react";
import { MarkdownBody, sanitizeMarkdownUrl } from "../components/MarkdownBody";

describe("MarkdownBody security and mention highlighting", () => {
  it("allows safe http/https/mailto links and strips javascript:/data:/vbscript: URLs", () => {
    expect(sanitizeMarkdownUrl("https://example.com/path")).toBe(
      "https://example.com/path",
    );
    expect(sanitizeMarkdownUrl("mailto:dev@example.com")).toBe(
      "mailto:dev@example.com",
    );
    expect(sanitizeMarkdownUrl("javascript:alert(1)")).toBe("");
    expect(sanitizeMarkdownUrl("JAVASCRIPT:alert(1)")).toBe("");
    expect(sanitizeMarkdownUrl("java\tscript:alert(1)")).toBe("");
    expect(sanitizeMarkdownUrl("data:text/html,<script>alert(1)</script>")).toBe(
      "",
    );
    expect(sanitizeMarkdownUrl("vbscript:msgbox(1)")).toBe("");

    const md = [
      "Visit [Docs](https://example.com/docs) or [BadJS](javascript:alert(1)) or [BadData](data:text/html,hi).",
    ].join("\n");

    const { container } = render(<MarkdownBody content={md} />);
    const anchors = Array.from(container.querySelectorAll("a"));
    expect(anchors).toHaveLength(1);
    expect(anchors[0].getAttribute("href")).toBe("https://example.com/docs");
    expect(anchors[0].getAttribute("rel")).toBe("noopener noreferrer");
    expect(anchors[0].getAttribute("target")).toBe("_blank");

    // Unsafe links must not render an executable anchor href.
    expect(container.textContent).toContain("BadJS");
    expect(container.textContent).toContain("BadData");
    expect(container.querySelector('a[href^="javascript:"]')).toBeNull();
    expect(container.querySelector('a[href^="data:"]')).toBeNull();
  });

  it("highlights @mentions outside code blocks/inline code and ignores email addresses", () => {
    const md = [
      "Hey @user and @director, email foo@bar.com and ignore `@lead` inline.",
      "",
      "```ts",
      "// @user inside fenced code must not highlight",
      "```",
    ].join("\n");

    const { container } = render(<MarkdownBody content={md} />);
    const chips = Array.from(container.querySelectorAll(".mention-chip")).map(
      (el) => ({
        text: el.textContent,
        isUser: el.classList.contains("mention-chip--user"),
      }),
    );

    expect(chips).toEqual([
      { text: "@user", isUser: true },
      { text: "@director", isUser: false },
    ]);
    expect(container.textContent).toContain("foo@bar.com");
  });
});
