//! Bluetooth LE advertisements, through BlueZ. BlueZ ends one when the D-Bus
//! connection that asked for it closes, so each has a connection of its own.

use std::{collections::HashMap, io};
use zbus::{
    fdo::ObjectManagerProxy,
    interface, proxy,
    zvariant::{ObjectPath, OwnedObjectPath, Value},
    Connection,
};

const PATH: &str = "/org/fileshare/airdrop/advert";

/// Keeps an advertisement going; dropping it ends it.
pub type Advertising = Box<dyn std::any::Any + Send + Sync>;

#[proxy(interface = "org.bluez.Adapter1", default_service = "org.bluez")]
trait Adapter1 {
    #[zbus(property)]
    fn powered(&self) -> zbus::Result<bool>;
}

#[proxy(
    interface = "org.bluez.LEAdvertisingManager1",
    default_service = "org.bluez"
)]
trait LEAdvertisingManager1 {
    fn register_advertisement(
        &self,
        advertisement: &ObjectPath<'_>,
        options: HashMap<&str, Value<'_>>,
    ) -> zbus::Result<()>;
}

/// A manufacturer's data and nothing else.
struct Advertisement {
    company: u16,
    data: Vec<u8>,
    interval_ms: u32,
}

#[interface(name = "org.bluez.LEAdvertisement1")]
impl Advertisement {
    fn release(&self) {}
    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        "peripheral".into()
    }
    #[zbus(property)]
    fn min_interval(&self) -> u32 {
        self.interval_ms
    }
    #[zbus(property)]
    fn max_interval(&self) -> u32 {
        self.interval_ms
    }
    #[zbus(property)]
    fn manufacturer_data(&self) -> HashMap<u16, Value<'_>> {
        HashMap::from([(self.company, Value::from(self.data.clone()))])
    }
}

/// An adapter that's on.
async fn adapter(conn: &Connection) -> zbus::Result<Option<OwnedObjectPath>> {
    let bluez = ObjectManagerProxy::new(conn, "org.bluez", "/").await?;
    for (path, interfaces) in bluez.get_managed_objects().await? {
        if interfaces
            .keys()
            .any(|i| i.as_str() == "org.bluez.Adapter1")
        {
            let adapter = Adapter1Proxy::builder(conn).path(path.clone())?;
            if adapter.build().await?.powered().await.unwrap_or(false) {
                return Ok(Some(path));
            }
        }
    }
    Ok(None)
}

/// Advertise `data` under `company`'s ID.
pub async fn advertise(company: u16, data: Vec<u8>, interval_ms: u32) -> io::Result<Advertising> {
    let start = async {
        let conn = Connection::system().await?;
        let Some(adapter) = adapter(&conn).await? else {
            return Ok(None);
        };
        let advert = Advertisement {
            company,
            data,
            interval_ms,
        };
        conn.object_server().at(PATH, advert).await?;
        let manager = LEAdvertisingManager1Proxy::builder(&conn).path(adapter)?;
        let path = ObjectPath::try_from(PATH)?;
        let manager = manager.build().await?;
        manager
            .register_advertisement(&path, HashMap::new())
            .await?;
        Ok::<_, zbus::Error>(Some(conn))
    };
    let conn = start.await.map_err(io::Error::other)?;
    let conn = conn.ok_or_else(|| io::Error::other("Bluetooth is off"))?;
    Ok(Box::new(conn))
}
