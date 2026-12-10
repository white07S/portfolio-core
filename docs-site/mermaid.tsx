'use client';

import { useTheme } from 'fumadocs-ui/provider/base';
import { useEffect, useId, useState } from 'react';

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
    // Natural size: on a phone a wide diagram scrolls in its frame instead of shrinking its text.
    flowchart: { useMaxWidth: false, wrappingWidth: 220, rankSpacing: 32, nodeSpacing: 32 },
    themeVariables: {
      darkMode: dark,
      fontFamily: getComputedStyle(document.body).fontFamily,
      fontSize: '14px',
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
  return (await mermaid.render(id, chart)).svg;
}

export function Mermaid({ chart }: { chart: string }) {
  const id = `mermaid-${useId().replace(/\W/g, '')}`;
  const { resolvedTheme } = useTheme();
  const [svg, setSvg] = useState('');

  useEffect(() => {
    let current = true;
    void draw(id, chart, resolvedTheme === 'dark').then((drawn) => {
      if (current) setSvg(drawn);
    });
    return () => {
      current = false;
    };
  }, [id, chart, resolvedTheme]);

  return (
    <div
      className="not-prose my-4 overflow-x-auto rounded-xl border bg-fd-background p-4 [&>svg]:mx-auto md:[&>svg]:h-auto md:[&>svg]:max-w-full"
      tabIndex={0}
      data-diagram=""
      dangerouslySetInnerHTML={{ __html: svg }}
    />
  );
}
