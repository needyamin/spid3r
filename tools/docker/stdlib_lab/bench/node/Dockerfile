FROM alpine:3.20
RUN apk add --no-cache nodejs npm
WORKDIR /app
COPY package.json server.js ./
RUN npm install --omit=dev --no-audit --no-fund
EXPOSE 8080
CMD ["node", "server.js"]
