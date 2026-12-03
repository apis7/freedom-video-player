# ---- build ----
FROM node:24-alpine AS build
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci
COPY . .
RUN npm run build \
 && node scripts/gen-nginx-redirects.mjs > /app/redirects.conf

# ---- serve ----
FROM nginx:alpine
COPY nginx.conf /etc/nginx/conf.d/default.conf
COPY --from=build /app/redirects.conf /etc/nginx/fvp/redirects.conf
COPY --from=build /app/dist /usr/share/nginx/html
EXPOSE 80
