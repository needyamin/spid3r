FROM alpine:3.20
RUN apk add --no-cache nginx php83 php83-fpm php83-pdo php83-pdo_pgsql php83-json php83-zlib
COPY nginx.conf /etc/nginx/nginx.conf
COPY index.php /var/www/index.php
RUN sed -i 's/^pm = .*/pm = static/' /etc/php83/php-fpm.d/www.conf \
    && sed -i 's/^pm.max_children = .*/pm.max_children = 16/' /etc/php83/php-fpm.d/www.conf \
    && sed -i 's/^listen = .*/listen = 127.0.0.1:9000/' /etc/php83/php-fpm.d/www.conf \
    && mkdir -p /run/nginx
EXPOSE 8080
CMD ["sh", "-c", "php-fpm83 -F & exec nginx -g 'daemon off;'"]
