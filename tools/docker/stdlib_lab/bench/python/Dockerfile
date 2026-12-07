FROM alpine:3.20
RUN apk add --no-cache python3 py3-pip py3-psycopg2 \
    && pip install --break-system-packages --no-cache-dir uvicorn
WORKDIR /app
COPY app.py ./
EXPOSE 8080
CMD ["uvicorn", "app:app", "--host", "0.0.0.0", "--port", "8080", "--workers", "2", "--no-access-log"]
