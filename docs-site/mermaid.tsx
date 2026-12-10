'use client';

import { useTheme } from 'fumadocs-ui/provider/base';
import { type CSSProperties, useEffect, useId, useState } from 'react';

const FONT = 14; // CSS pixels, a diagram's text at its natural size
const SMALLEST = 12; // and the least it is ever scaled down to

// A token's value as the `rgb()` string Mermaid can read.
function colour(token: string) {
  const probe = document.body.appendChild(document.createElement('span'));
  probe.style.color = `var(${token})`;
  const value = getComputedStyle(probe).color;
  probe.remove();
  return value;
}

async function draw(id: string, chart: string, dark: boolean) {
  const [{ default: mermaid }] = await Promise.all([import('mermaid'), document.fonts.ready]);
  // The colours are read after the imports, when the scheme's class is already on <html>.
  const text = colour('--color-fd-foreground');
  const mark = colour('--accent-mark');
  const box = colour('--color-fd-card');
  mermaid.initialize({
    startOnLoad: false,
    securityLevel: 'strict',
    theme: 'base',
    look: 'classic',
    flowchart: { useMaxWidth: false, minNodeWidth: 0, wrappingWidth: 220, rankSpacing: 32, nodeSpacing: 32 },
    themeVariables: {
      darkMode: dark,
      fontFamily: getComputedStyle(document.body).fontFamily,
      fontSize: `${FONT}px`,
      background: colour('--color-fd-background'),
      primaryColor: box,
      primaryTextColor: text,
      primaryBorderColor: mark,
      lineColor: mark,
      textColor: text,
      titleColor: text,
      clusterBkg: colour('--color-fd-muted'),
      clusterBorder: mark,
      edgeLabelBackground: colour('--color-fd-background'),
    },
  });
  const { svg } = await mermaid.render(id, chart);
  const parsed = document.createElement('template');
  parsed.innerHTML = svg;
  const { width } = parsed.content.querySelector('svg')!.viewBox.baseVal;
  // Narrower than this, the text would be too small: the diagram scrolls in its frame instead.
  return { svg, narrowest: (width * SMALLEST) / FONT };
}

export function Mermaid({ chart }: { chart: string }) {
  const id = `mermaid-${useId().replace(/\W/g, '')}`;
  const { resolvedTheme } = useTheme();
  const [{ svg, narrowest }, setDrawn] = useState({ svg: '', narrowest: 0 });

  useEffect(() => {
    let current = true;
    void draw(id, chart, resolvedTheme === 'dark').then((drawn) => {
      if (current) setDrawn(drawn);
    });
    return () => {
      current = false;
    };
  }, [id, chart, resolvedTheme]);

  return (
    <div
      className="not-prose my-4 overflow-x-auto rounded-xl border bg-fd-background p-4 [&>svg]:mx-auto [&>svg]:h-auto [&>svg]:max-w-full [&>svg]:min-w-(--narrowest)"
      style={{ '--narrowest': `${narrowest}px` } as CSSProperties}
      tabIndex={0}
      data-diagram=""
      dangerouslySetInnerHTML={{ __html: svg }}
    />
  );
}
