import { loader } from 'fumadocs-core/source';
import { remarkMdxMermaid } from 'fumadocs-core/mdx-plugins';
import { applyMdxPreset } from 'fumadocs-mdx/config';
import { defineDocs } from 'fumadocs-mdx/macro';

// `content/` is written by generate.py.
// A ```mermaid block becomes a <Mermaid> element, drawn in the browser.
const docs = defineDocs({
  dir: 'content',
  docs: {
    mdxOptions: applyMdxPreset({ remarkPlugins: (plugins) => [remarkMdxMermaid, ...plugins] }),
  },
});

export const source = loader({ baseUrl: '/', source: docs.toFumadocsSource() });
