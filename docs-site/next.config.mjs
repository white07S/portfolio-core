import { createMDX } from 'fumadocs-mdx/next';

// Where the site is served from: '' for the root of a host, or e.g. '/portfolio-core'.
const basePath = process.env.DOCS_BASE_PATH ?? '';

/** @type {import('next').NextConfig} */
const config = {
  output: 'export',
  trailingSlash: true,
  basePath,
  env: { NEXT_PUBLIC_BASE_PATH: basePath },
  images: { unoptimized: true },
  agentRules: false,
};

export default createMDX()(config);
