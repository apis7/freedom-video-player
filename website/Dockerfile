# ---- build ----
FROM node:24-alpine AS build
WORKDIR /app
COPY package.json package-lock.json ./
# npm on Windows writes a lock file that misses some Linux-only optional
# packages (@emnapi/*), which makes `npm ci` refuse it. Fall back to a
# normal install that respects the locked versions and fills those in.
RUN npm ci --no-audit --no-fund || npm install --no-audit --no-fund
COPY . .
RUN npm run build \
 && node scripts/gen-nginx-redirects.mjs > /app/redirects.conf

# ---- serve ----
FROM nginx:alpine
COPY nginx.conf /etc/nginx/conf.d/default.conf
COPY --from=build /app/redirects.conf /etc/nginx/fvp/redirects.conf
COPY --from=build /app/dist /usr/share/nginx/html
EXPOSE 80
