- **Picsou now lives in the `Picsou-Finance` organization.** New versions are published at
  `ghcr.io/picsou-finance/picsou-finance`, and copied to `ghcr.io/cloeille/picsou-finance`. A Docker or Helm
  install that follows releases or `nightly` keeps updating with nothing to change. The Helm chart pulls its
  images from the new address. A Helm install that follows `main` (`--devel`) must take the chart from
  `oci://ghcr.io/picsou-finance/charts/picsou`.
