/**
 * @type {import('next').NextConfig}
 **/

const nextConfig = {
  output: "export",
  // Next only lowers our own code, not what comes from node_modules.
  // electron-log ships class fields, a syntax error before Safari 14.1: on a
  // Mac that never updated Safari the whole script is rejected and the window
  // stays empty. See "browserslist" in package.json for the targets.
  transpilePackages: ["electron-log"],
  images: {
    unoptimized: true,
  },
  experimental: {
    externalDir: true,
  },
  compiler: {
    removeConsole: process.env.NODE_ENV === "production",
  },
};

module.exports = nextConfig;
