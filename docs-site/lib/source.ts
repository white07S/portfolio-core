import { loader } from 'fumadocs-core/source';
import { defineDocs } from 'fumadocs-mdx/macro';

// `content/` is written by generate.py.
const docs = defineDocs({ dir: 'content' });

export const source = loader({ baseUrl: '/', source: docs.toFumadocsSource() });
