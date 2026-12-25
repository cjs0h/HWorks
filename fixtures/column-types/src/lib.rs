#![forbid(unsafe_code)]

use hworks::prelude::*;

pub mod invoice {
    use hworks::sea_orm;
    use hworks::sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "invoice")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub issued: Date,
        pub printed: Time,
        pub booked: DateTime,
        pub created: DateTimeUtc,
        pub paid: Option<DateTimeWithTimeZone>,
        pub total: Decimal,
        pub exact: BigDecimal,
        pub notes: Json,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

use hworks::sea_orm::entity::prelude::{
    BigDecimal, Date, DateTime, DateTimeUtc, DateTimeWithTimeZone, Decimal, Json, Time, Uuid,
};

#[dto]
pub struct Line {
    pub id: Uuid,
    pub issued: Date,
    pub printed: Time,
    pub booked: DateTime,
    pub created: DateTimeUtc,
    pub paid: Option<DateTimeWithTimeZone>,
    pub total: Decimal,
    pub exact: BigDecimal,
    pub notes: Json,
}

#[request]
pub struct InvoiceRequest {
    pub id: Uuid,
    pub issued: Date,
    pub printed: Time,
    pub booked: DateTime,
    pub created: DateTimeUtc,
    pub paid: Option<DateTimeWithTimeZone>,
    pub total: Decimal,
    pub exact: BigDecimal,
    pub notes: Json,
    pub line: Line,
}

#[response]
pub struct InvoiceResponse {
    pub id: Uuid,
    pub issued: Date,
    pub printed: Time,
    pub booked: DateTime,
    pub created: DateTimeUtc,
    pub paid: Option<DateTimeWithTimeZone>,
    pub total: Decimal,
    pub exact: BigDecimal,
    pub notes: Json,
    pub line: Line,
}

#[endpoint]
pub struct CreateInvoice;

impl Endpoint for CreateInvoice {
    type Request = InvoiceRequest;
    type Response = InvoiceResponse;

    fn configure(c: &mut Config<Self>) {
        c.post("/invoices").allow_anonymous();
    }

    async fn handle(&self, req: InvoiceRequest) -> Result<InvoiceResponse> {
        Ok(InvoiceResponse {
            id: req.id,
            issued: req.issued,
            printed: req.printed,
            booked: req.booked,
            created: req.created,
            paid: req.paid,
            total: req.total,
            exact: req.exact,
            notes: req.notes,
            line: req.line,
        })
    }
}

#[cfg(test)]
mod tests {
    use hworks::http::Method;
    use hworks::prelude::*;
    use hworks::serde_json::{Value, json};

    async fn app() -> TestApp {
        TestApp::new(App::new().openapi("Invoices", "1")).await
    }

    fn line() -> Value {
        json!({
            "id": "67e55044-10b1-426f-9247-bb680e5fe0c8",
            "issued": "2026-01-02",
            "printed": "03:04:05",
            "booked": "2026-01-02T03:04:05",
            "created": "2026-01-02T03:04:05Z",
            "paid": "2026-01-02T03:04:05+01:00",
            "total": "12.50",
            "exact": "12345678901234567890.000000000001",
            "notes": {"a": [1]},
        })
    }

    #[tokio::test]
    async fn the_column_types_are_read_and_written() {
        let mut body = line();
        body["line"] = line();
        let res = app()
            .await
            .request(Method::POST, "/invoices")
            .json(&body)
            .send()
            .await;
        assert_eq!(res.status(), 200);
        assert_eq!(res.json(), body);
    }

    #[tokio::test]
    async fn the_document_shows_the_format_of_each() {
        let res = app()
            .await
            .request(Method::GET, "/openapi.json")
            .send()
            .await;
        let document = res.json();
        let schemas = &document["components"]["schemas"];
        for name in ["InvoiceRequest", "Line", "InvoiceResponse"] {
            let properties = &schemas[name]["properties"];
            for (field, format) in [
                ("id", "uuid"),
                ("issued", "date"),
                ("printed", "partial-time"),
                ("booked", "partial-date-time"),
                ("created", "date-time"),
                ("paid", "date-time"),
            ] {
                assert_eq!(properties[field]["format"], format, "{name}.{field}");
            }
            // A decimal is text with a pattern, as JSON Schema has no format for it.
            for field in ["total", "exact"] {
                assert!(properties[field]["pattern"].is_string(), "{name}.{field}");
            }
        }
    }
}
