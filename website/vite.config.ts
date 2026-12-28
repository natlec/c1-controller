import { defineConfig } from 'vite'
import { readFileSync } from 'fs'
import { resolve } from 'path'
import basicSsl from '@vitejs/plugin-basic-ssl'

// The app's version, from the first `version = "..."` line of Cargo.toml,
// which `make bump` keeps up to date.
const cargo = readFileSync(resolve(import.meta.dirname, '../Cargo.toml'), 'utf8')
const version = cargo.match(/^version = "(.+)"$/m)?.[1]
if (!version) throw new Error('No version found in Cargo.toml')

export default defineConfig({
    root: 'src',
    publicDir: resolve(import.meta.dirname, 'public'),
    plugins: [
        basicSsl(),
        {
            name: 'latest-version',
            transformIndexHtml: (html) => html.replaceAll('${LATEST_VERSION}', `${version}`),
        },
    ],
    server: {
        host: true,
        port: 1999,
    },
    build: {
        outDir: resolve(import.meta.dirname, 'dist'),
        emptyOutDir: true,
        rollupOptions: {
            input: {
                main: resolve(import.meta.dirname, 'src/index.html'),
            },
        },
    }
})