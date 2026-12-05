install:
	poetry install

lint:
	poetry run pre-commit run -a

image:
	docker build -f Dockerfile.rs -t iopac:latest .

check:
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
	cargo test --locked
