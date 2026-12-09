# LOC Setup page

A static page that configures one LoRa Online Control device (node or
gateway) over Bluetooth. It is an installable PWA and works offline after the
first visit. No build step.

## Requirements

Web Bluetooth only works on a secure origin (HTTPS) in Chrome on Android or
desktop. iPhone Safari does not support it. `http://localhost` also counts as
secure, for testing.

## Publish

GitLab Pages: add a job to `.gitlab-ci.yml` that copies the folder to `public/`:

    pages:
      script: [ "mkdir public && cp -r setup-page/* public/" ]
      artifacts: { paths: [ public ] }

Codeberg Pages: push the contents of `setup-page/` to the `pages` branch of a
repo; it is served at `https://<user>.codeberg.page/<repo>/`.

## Use

1. Start (power-cycle) the device. It advertises as `LOC <role> <number>` for 2 minutes.
2. Open the page in Chrome, tap Connect, pick the device.
3. Edit the settings, tap Save. The device restarts when it reports success.

Secrets show as `•••`; leave them untouched to keep the stored value.
Open `index.html?mock=1` to try the page with a fake device (add `&auto=1` to
connect right away).
