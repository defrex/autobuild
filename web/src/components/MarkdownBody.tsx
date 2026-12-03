import React, { useState } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { Check, Copy } from "lucide-react";
import { splitMentions } from "../utils/mentions";

const ALLOWED_PROTOCOLS = new Set(["http:", "https:", "mailto:"]);

/**
 * Sanitizes markdown link URLs, allowing ONLY `http:`, `https:`, and `mailto:`
 * schemes (and relative fragment/path links without a dangerous scheme).
 * Returns `""` for unsafe schemes (`javascript:`, `data:`, `vbscript:`, etc.)
 * so no executable `href` is ever rendered.
 */
export function sanitizeMarkdownUrl(rawUrl: string): string {
  const trimmed = rawUrl.trim();
  if (!trimmed) {
    return "";
  }
  // Reject control chars / whitespace smuggling before a colon (e.g. `java\tscript:`).
  const normalized = trimmed.replace(/[\u0000-\u0020]+/g, "");
  const colonIdx = normalized.indexOf(":");
  if (colonIdx !== -1) {
    const slashIdx = normalized.indexOf("/");
    const hashIdx = normalized.indexOf("#");
    const queryIdx = normalized.indexOf("?");
    const firstDelim = Math.min(
      slashIdx === -1 ? Infinity : slashIdx,
      hashIdx === -1 ? Infinity : hashIdx,
      queryIdx === -1 ? Infinity : queryIdx,
    );
    if (colonIdx < firstDelim) {
      const protocol = normalized.slice(0, colonIdx + 1).toLowerCase();
      if (!ALLOWED_PROTOCOLS.has(protocol)) {
        return "";
      }
    }
  }

  try {
    const parsed = new URL(trimmed, "https://local.invalid");
    if (!ALLOWED_PROTOCOLS.has(parsed.protocol.toLowerCase())) {
      return "";
    }
    return trimmed;
  } catch {
    return "";
  }
}

function InlineCode({
  className,
  children,
  ...props
}: React.HTMLAttributes<HTMLElement>) {
  return (
    <code className={className ? className : "md-inline-code"} {...props}>
      {children}
    </code>
  );
}

function renderMentionNodes(
  children: React.ReactNode,
  keyPrefix = "m",
): React.ReactNode {
  return React.Children.map(children, (child, idx) => {
    if (typeof child === "string") {
      const segments = splitMentions(child);
      if (segments.length === 1 && segments[0].type === "text") {
        return child;
      }
      return segments.map((seg, segIdx) =>
        seg.type === "mention" ? (
          <span
            key={`${keyPrefix}-${idx}-${segIdx}`}
            className={
              seg.isUser ? "mention-chip mention-chip--user" : "mention-chip"
            }
          >
            {seg.value}
          </span>
        ) : (
          <React.Fragment key={`${keyPrefix}-${idx}-${segIdx}`}>
            {seg.value}
          </React.Fragment>
        ),
      );
    }
    if (React.isValidElement<{ children?: React.ReactNode }>(child)) {
      const tag = typeof child.type === "string" ? child.type : null;
      // Never highlight mentions inside inline code or fenced pre blocks.
      if (
        tag === "code" ||
        tag === "pre" ||
        child.type === InlineCode ||
        child.type === FencedCodeBlock
      ) {
        return child;
      }
      if (child.props && child.props.children !== undefined) {
        return React.cloneElement(child, {
          children: renderMentionNodes(
            child.props.children,
            `${keyPrefix}-${idx}`,
          ),
        });
      }
    }
    return child;
  });
}

function FencedCodeBlock({
  className,
  children,
}: {
  className?: string;
  children?: React.ReactNode;
}) {
  const [copied, setCopied] = useState(false);
  const langMatch = /language-([^\s]+)/.exec(className ?? "");
  const lang = langMatch ? langMatch[1] : "";
  const rawText = String(children ?? "").replace(/\n$/, "");

  const handleCopy = () => {
    if (typeof navigator !== "undefined" && navigator.clipboard) {
      navigator.clipboard.writeText(rawText).catch(() => {});
    }
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1500);
  };

  return (
    <div className="md-codeblock">
      <div className="md-codeblock__header">
        <span className="md-codeblock__lang">{lang || "code"}</span>
        <button
          type="button"
          className="md-codeblock__copy"
          onClick={handleCopy}
          aria-label="Copy code"
        >
          {copied ? <Check size={13} /> : <Copy size={13} />}
          <span>{copied ? "Copied" : "Copy"}</span>
        </button>
      </div>
      <pre className="md-codeblock__pre">
        <code className={className}>{children}</code>
      </pre>
    </div>
  );
}

export interface MarkdownBodyProps {
  content: string;
  highlightMentions?: boolean;
  className?: string;
}

export const MarkdownBody = React.memo(function MarkdownBody({
  content,
  highlightMentions = true,
  className,
}: MarkdownBodyProps) {
  const maybeHighlight = (children: React.ReactNode) =>
    highlightMentions ? renderMentionNodes(children) : children;

  return (
    <div className={`md-body${className ? ` ${className}` : ""}`}>
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        urlTransform={(url) => sanitizeMarkdownUrl(url)}
        components={{
          p: ({ children }) => <p>{maybeHighlight(children)}</p>,
          li: ({ children }) => <li>{maybeHighlight(children)}</li>,
          blockquote: ({ children }) => (
            <blockquote>{maybeHighlight(children)}</blockquote>
          ),
          h1: ({ children }) => <h1>{maybeHighlight(children)}</h1>,
          h2: ({ children }) => <h2>{maybeHighlight(children)}</h2>,
          h3: ({ children }) => <h3>{maybeHighlight(children)}</h3>,
          h4: ({ children }) => <h4>{maybeHighlight(children)}</h4>,
          td: ({ children }) => <td>{maybeHighlight(children)}</td>,
          th: ({ children }) => <th>{maybeHighlight(children)}</th>,
          a: ({ href, children }) => {
            const safeHref = href ? sanitizeMarkdownUrl(href) : "";
            if (!safeHref) {
              return (
                <span className="md-unsafe-link" title="Unsafe link removed">
                  {children}
                </span>
              );
            }
            const isExternal =
              safeHref.startsWith("http://") ||
              safeHref.startsWith("https://");
            return (
              <a
                href={safeHref}
                target={isExternal ? "_blank" : undefined}
                rel={isExternal ? "noopener noreferrer" : undefined}
              >
                {children}
              </a>
            );
          },
          pre: ({ children }) => {
            const onlyChild = React.Children.toArray(children)[0];
            if (
              React.isValidElement<{
                className?: string;
                children?: React.ReactNode;
              }>(onlyChild) &&
              (onlyChild.type === "code" || onlyChild.type === InlineCode)
            ) {
              return (
                <FencedCodeBlock className={onlyChild.props.className}>
                  {onlyChild.props.children}
                </FencedCodeBlock>
              );
            }
            return <pre className="md-codeblock__pre">{children}</pre>;
          },
          code: InlineCode,
        }}
      >
        {content}
      </ReactMarkdown>
    </div>
  );
});
