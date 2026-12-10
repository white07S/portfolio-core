import { createFromSource } from 'fumadocs-core/search/server';
import { source } from '@/lib/source';

// The whole index is written to one file at build time; the browser searches it itself.
export const revalidate = false;
export const { staticGET: GET } = createFromSource(source);
