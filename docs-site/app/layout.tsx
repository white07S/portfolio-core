import { DocsLayout } from 'fumadocs-ui/layouts/notebook';
import { RootProvider } from 'fumadocs-ui/provider/next';
import type { Metadata } from 'next';
import type { ReactNode } from 'react';
import { source } from '@/lib/source';
import './global.css';

export const metadata: Metadata = {
  title: { default: 'Portfolio Core', template: '%s · Portfolio Core' },
};

const search = { type: 'static' as const, api: `${process.env.NEXT_PUBLIC_BASE_PATH}/api/search` };

export default function Layout({ children }: { children: ReactNode }) {
  return (
    <html lang="en" suppressHydrationWarning>
      <body className="flex min-h-screen flex-col">
        <RootProvider search={{ options: search }}>
          <DocsLayout
            tree={source.getPageTree()}
            tabMode="navbar"
            nav={{ mode: 'top', title: 'Portfolio Core' }}
            githubUrl="https://github.com/white07S/portfolio-core"
          >
            {children}
          </DocsLayout>
        </RootProvider>
      </body>
    </html>
  );
}
