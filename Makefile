DOCKER := $(shell command -v docker 2>/dev/null || command -v podman 2>/dev/null)

.PHONY: build-release build-debug build-frontend image-release image-debug clean

build-release:
	cargo build --release --package prevant

build-debug:
	cargo build --package prevant

build-frontend:
	cd frontend && pnpm ci && pnpm run build

release-image: build-release build-frontend
	$(DOCKER) build -t aixigo/prevant:latest .

debug-image: build-debug build-frontend
	$(DOCKER) build --build-arg variant=debug -t aixigo/prevant:latest .

clean:
	rm -f prevant
