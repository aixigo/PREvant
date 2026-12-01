FROM gcr.io/distroless/cc-debian13
ARG variant=release
LABEL maintainer="marc.schreiber@aixigo.de"

WORKDIR /app
EXPOSE 80
ENV ROCKET_PROFILE=staging RUST_LOG=info
CMD ["./prevant"]

COPY frontend/dist /app/frontend/
COPY api/res/Rocket.toml api/res/config.toml /app/
COPY api/res/openapi.yml /app/res/
COPY target/${variant}/prevant /app/prevant
